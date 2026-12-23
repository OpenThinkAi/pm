//! Structured markers (AGT-1342; projects/pm/README.md §Data model
//! "Structured markers"): `pm hold`, `pm holds`, `pm waive`, and the fixed
//! marker block `pm show` prints. `not_before=` / `parked=` are `pm set`
//! assignments, parsed in `verbs::parse_assignment` with the strict date
//! rules of [`pm_core::markers`].
//!
//! Markers are ticket fields, never description text: every one is an op
//! (`hold.set`, `hold.clear`, `field.set waivers|not_before|parked`).

use std::collections::BTreeSet;

use pm_core::markers::{MarkerError, date_from_ms, normalize_rule, with_waiver};
use pm_core::op::{FieldSet, HoldSet};
use pm_core::{Hold, Payload, Ticket, Waiver};
use pm_store::TicketFilter;
use serde_json::json;
use ulid::Ulid;

use crate::exit::{CliError, Result};
use crate::verbs::{Ctx, SCHEMA, Stamper, display_id, find, non_empty, print_json, ticket_json};

impl From<MarkerError> for CliError {
    fn from(e: MarkerError) -> Self {
        CliError::usage(e)
    }
}

/// `pm hold AGT-N "why"` sets `hold{reason, by, at}` (`by` is this
/// command's actor, `at` its op's HLC); `pm hold --clear AGT-N` clears it.
/// Clearing a ticket that is not held is a no-op, not an error. AGT-1576:
/// several ids (`pm hold AGT-1 AGT-2 "why"`, or `AGT-1,AGT-2`) are held or
/// cleared in one `commit_batch`, every id resolved first (`crate::bulk`).
pub fn hold(ctx: &Ctx<'_>, positionals: &[String], clear: bool) -> Result<()> {
    let (refs, reason) = crate::bulk::split_text(
        positionals,
        clear,
        "a hold reason",
        "a hold reason is required (or --clear to release the hold)",
        "a hold reason and --clear are mutually exclusive",
    )?;
    let reason = reason.map(|r| non_empty("hold reason", r)).transpose()?;
    let actor = ctx.actor()?;
    let (mut store, ws) = ctx.open()?;
    let targets = crate::bulk::resolve(&store, &ws, refs)?;
    let mut stamper = Stamper::new(&store, actor.clone())?;
    let mut ops = Vec::new();
    let mut results: Vec<(Ulid, &str)> = Vec::new();
    for ticket in &targets.tickets {
        match &reason {
            Some(reason) => {
                ops.push(stamper.op_with_hlc(ticket.id, |hlc| {
                    Payload::HoldSet(HoldSet {
                        hold: Hold {
                            reason: reason.clone(),
                            by: actor.clone(),
                            at: hlc,
                        },
                    })
                }));
                results.push((ticket.id, "held"));
            }
            None if ticket.hold.is_none() => {
                eprintln!("pm: {} is not held", display_id(&ws, ticket));
                results.push((ticket.id, "not-held"));
            }
            None => {
                ops.push(stamper.op(ticket.id, Payload::HoldClear));
                results.push((ticket.id, "cleared"));
            }
        }
    }
    if !ops.is_empty() {
        store.commit_batch(&ops, &[])?;
    }
    crate::bulk::print_results(ctx, &store, &ws, targets.many, &results)
}

pub struct HoldsArgs {
    pub project: Option<String>,
    pub ids: Vec<String>,
}

/// `pm holds [--project P | --ids …]` (AGT-1380 AC1): every live held
/// ticket (tombstoned and archived ones excluded, as `Store::tickets`
/// does), numbered order. `--ids` scopes exactly like `pm ready --ids`: an
/// unknown id is exit `3`, and only the held tickets among that set are
/// listed.
pub fn holds(ctx: &Ctx<'_>, args: HoldsArgs) -> Result<()> {
    let (store, ws) = ctx.open()?;
    let ids: Option<BTreeSet<Ulid>> = if args.ids.is_empty() {
        None
    } else {
        Some(
            args.ids
                .iter()
                .map(|r| find(&store, &ws, r).map(|t| t.id))
                .collect::<Result<BTreeSet<Ulid>>>()?,
        )
    };
    if let Some(p) = &args.project {
        require_project(&store, p)?;
    }
    let tickets = match &ids {
        Some(id_set) => store
            .all_tickets()?
            .into_iter()
            .filter(|t| {
                id_set.contains(&t.id) && !t.deleted && t.archived_at.is_none() && t.hold.is_some()
            })
            .collect::<Vec<_>>(),
        None => store.tickets(&TicketFilter {
            project: args.project.clone().into_iter().collect(),
            held: true,
            ..TicketFilter::default()
        })?,
    };
    if ctx.json {
        let tickets = tickets
            .iter()
            .map(|t| ticket_json(&ws, &store, t))
            .collect::<Result<Vec<_>>>()?;
        print_json(&json!({ "schema": SCHEMA, "tickets": tickets }));
        return Ok(());
    }
    for t in &tickets {
        if let Some(hold) = &t.hold {
            println!(
                "{}  {}  [{}]",
                display_id(&ws, t),
                crate::text::inline(&t.title),
                crate::text::inline(&describe_hold(hold))
            );
        }
    }
    Ok(())
}

/// `pm waive AGT-N <rule> "reason"`: records (or re-reasons) a waiver of a
/// hygiene rule. The waiver list is one LWW register, so this reads the
/// current list, extends it, and sets the whole list.
pub fn waive(ctx: &Ctx<'_>, reference: &str, rule: &str, reason: &str) -> Result<()> {
    let waiver = Waiver {
        rule: normalize_rule(rule)?,
        reason: non_empty("waiver reason", reason)?,
    };
    let actor = ctx.actor()?;
    let (mut store, ws) = ctx.open()?;
    let ticket = find(&store, &ws, reference)?;
    let waivers = with_waiver(&ticket.waivers, waiver);
    let mut stamper = Stamper::new(&store, actor)?;
    store.commit(&stamper.op(ticket.id, Payload::FieldSet(FieldSet::Waivers(waivers))))?;
    print_result(ctx, &store, &ws, ticket.id)
}

/// `pm show`'s marker block: always after the ticket's fields and before
/// its description, one line per marker, omitted when there are none.
pub fn print_block(t: &Ticket) {
    let lines = block_lines(t);
    if lines.is_empty() {
        return;
    }
    println!("markers:");
    for line in lines {
        println!("  {line}");
    }
}

fn block_lines(t: &Ticket) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(hold) = &t.hold {
        lines.push(format!("hold:        {}", describe_hold(hold)));
    }
    if let Some(nb) = &t.not_before {
        lines.push(format!(
            "not-before:  {}{}",
            nb.date,
            ignored(nb.is_valid())
        ));
    }
    if let Some(parked) = &t.parked {
        lines.push(format!(
            "parked:      {}{}",
            parked.until,
            ignored(parked.is_valid())
        ));
    }
    for w in &t.waivers {
        lines.push(format!("waiver:      {}: {}", w.rule, w.reason));
    }
    // Synced text: no line may steer the terminal or fake another line.
    lines.iter().map(|l| crate::text::inline(l)).collect()
}

/// Says a synced marker value is not a date, so it gates nothing (AGT-3120).
fn ignored(valid: bool) -> &'static str {
    if valid { "" } else { " (not a date; ignored)" }
}

pub(crate) fn describe_hold(hold: &Hold) -> String {
    format!(
        "{} (by {}, {})",
        hold.reason,
        hold.by,
        date_from_ms(hold.at.wall_ms)
    )
}

pub(crate) fn require_project(store: &pm_store::Store, project: &str) -> Result<()> {
    if store.project(project)?.is_none() {
        return Err(CliError::not_found(format!("no project '{project}'")));
    }
    Ok(())
}

fn print_result(
    ctx: &Ctx<'_>,
    store: &pm_store::Store,
    ws: &pm_core::Workspace,
    id: ulid::Ulid,
) -> Result<()> {
    let ticket = store
        .ticket(id)?
        .ok_or_else(|| CliError::error(format!("ticket {id} vanished after mutation")))?;
    if ctx.json {
        print_json(&ticket_json(ws, store, &ticket)?);
    } else {
        println!("{}", display_id(ws, &ticket));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_core::{ActorId, Hlc, NotBefore, Parked};

    #[test]
    fn marker_block_is_fixed_order_and_empty_without_markers() {
        let mut t: Ticket = serde_json::from_value(json!({
            "id": ulid::Ulid::nil(), "number": 1, "title": "t", "state": "triage",
            "priority": "medium", "project": null, "repo": null, "assignee": null,
            "description": "hold: not a marker\n", "labels": [],
            "created": {"wall_ms": 0, "counter": 0}, "updated": {"wall_ms": 0, "counter": 0},
            "archived_at": null, "deleted": false, "linked_github": null, "linked_pr": null,
            "linear": null, "source": null, "hold": null, "waivers": [],
            "not_before": null, "parked": null, "ext": {}
        }))
        .unwrap();
        assert!(block_lines(&t).is_empty());
        t.waivers = vec![Waiver {
            rule: "R1".into(),
            reason: "standalone".into(),
        }];
        t.parked = Some(Parked {
            until: "forever".into(),
        });
        t.not_before = Some(NotBefore {
            date: "2026-10-01".into(),
        });
        t.hold = Some(Hold {
            reason: "needs Matt".into(),
            by: ActorId::new("matt"),
            at: Hlc::new(1_790_000_000_000, 0),
        });
        assert_eq!(
            block_lines(&t),
            [
                "hold:        needs Matt (by matt, 2026-09-21)",
                "not-before:  2026-10-01",
                "parked:      forever",
                "waiver:      R1: standalone",
            ]
        );

        // AGT-3120: a synced value that is no date is cleaned and called out.
        t.hold = None;
        t.waivers.clear();
        t.not_before = Some(NotBefore {
            date: "\u{1b}[2J~\nhold: x".into(),
        });
        t.parked = Some(Parked {
            until: "Forever".into(),
        });
        assert_eq!(
            block_lines(&t),
            [
                "not-before:  [2J~ hold: x (not a date; ignored)",
                "parked:      Forever (not a date; ignored)",
            ]
        );
    }
}

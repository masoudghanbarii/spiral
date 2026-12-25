//! `spiral governance` — the improvement-PR intake's CLI face (issue
//! #180, ADR-0001 D2).
//!
//! `spiral governance intake --body-file <path>` reads one pull-request
//! body, parses its `<!-- governance-proposal -->` block
//! ([`spiral_core::governance::parse_proposal`]), judges it fail-closed
//! with the committed protocol ([`spiral_core::governance::intake_verdict`])
//! and prints one JSON line. A body without a block is the no-proposal
//! rejection: fail closed, nothing parsed — and nothing recorded, the
//! span needs the lane a block alone names.
//!
//! The `[governance_intake]` factory table arms the appends: under
//! `off` (the default, no table) the verdict is still printed — the
//! read is pure — but no span is appended. Under `shadow` a rejection
//! records and does not drive the caller (exit 0). Under `on` a
//! rejection is enforcement: exit 1. The span append rides
//! [`spiral_core::governance::intake_span`] and the state fold turns a
//! `rejected` decision into a failed item (the anti-churn precedent).

use spiral_core::factory::{Factory, Mode};
use spiral_core::governance::{intake_span, intake_verdict, parse_proposal, Proposal};
use spiral_core::span::ItemRef;
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::path::{Path, PathBuf};

use crate::ingest::UNVERSIONED;
use crate::run;

/// The usage block.
pub const USAGE: &str = "usage: spiral governance intake --body-file <path> [--item owner/repo#issue] [--record] [--run <n>] [--check] [--root <dir>] [--store <dir>]\n\nread one pull-request body, judge its <!-- governance-proposal -->\nblock fail-closed with the committed protocol, and print one JSON\nline: {\"decision\", \"lane\", \"pillar\", \"invariants\", \"reasons\", \"mode\",\n\"spans_recorded\"}. decisions: \"accepted\" or \"rejected\" — a body without\na block is the no-proposal rejection. exit 0 for accepted (any mode)\nand for a rejection under [governance_intake] off/shadow; exit 1 for a\nrejection under on, and for a failed store read or append; exit 2 on a\nusage error or an unreadable body. --record (requires --item) appends\nthe governance_intake span under mode != off; --check evaluates\nwithout touching the store\n";

/// The `spiral governance` entry point; `args` is everything after
/// `governance`.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("intake") => intake(&args[1..]),
        _ => {
            eprintln!("spiral governance: expected 'intake'\n\n{USAGE}");
            2
        }
    }
}

/// One parsed flag set: the body file, the optional item and run, the
/// record and check flags, the checkout root and the store home.
struct Flags {
    body_file: Option<PathBuf>,
    item: Option<ItemRef>,
    run: Option<u64>,
    record: bool,
    check: bool,
    root: PathBuf,
    store: Option<PathBuf>,
}

/// Parse the flags. An unrecognized flag (or a missing value) prints
/// and returns `None`.
fn flags_of(input: &[String]) -> Option<Flags> {
    let mut flags = Flags {
        body_file: None,
        item: None,
        run: None,
        record: false,
        check: false,
        root: PathBuf::from("."),
        store: None,
    };
    let mut i = 0;
    while i < input.len() {
        match input[i].as_str() {
            "--body-file" => {
                i += 1;
                let value = input.get(i).cloned().or_else(|| {
                    eprintln!("spiral governance: --body-file requires a value");
                    None
                })?;
                flags.body_file = Some(PathBuf::from(value));
            }
            "--item" => {
                i += 1;
                let value = input.get(i).cloned().or_else(|| {
                    eprintln!("spiral governance: --item requires a value");
                    None
                })?;
                match value.parse::<ItemRef>() {
                    Ok(item) => flags.item = Some(item),
                    Err(e) => {
                        eprintln!("spiral governance: --item {e}");
                        return None;
                    }
                }
            }
            "--run" => {
                i += 1;
                let value = input.get(i).cloned().or_else(|| {
                    eprintln!("spiral governance: --run requires a number");
                    None
                })?;
                flags.run = value.trim().parse::<u64>().ok();
            }
            "--record" => flags.record = true,
            "--check" => flags.check = true,
            "--root" => {
                i += 1;
                let value = input.get(i).cloned().or_else(|| {
                    eprintln!("spiral governance: --root requires a value");
                    None
                })?;
                flags.root = PathBuf::from(value);
            }
            "--store" => {
                i += 1;
                let value = input.get(i).cloned().or_else(|| {
                    eprintln!("spiral governance: --store requires a value");
                    None
                })?;
                flags.store = Some(PathBuf::from(value));
            }
            _ => {
                eprintln!("spiral governance: unknown flag {}", input[i]);
                return None;
            }
        }
        i += 1;
    }
    if flags.record && flags.item.is_none() {
        eprintln!("spiral governance: --record requires --item owner/repo#issue");
        return None;
    }
    if flags.record && flags.check {
        eprintln!("spiral governance: --record and --check cannot ride together");
        return None;
    }
    Some(flags)
}

/// One body's verdict, as the JSON line and the exit code spell it.
struct Report {
    decision: &'static str,
    /// The block's lane label; `None` when nothing parsed — the
    /// no-proposal rejection.
    lane: Option<&'static str>,
    pillars: Option<String>,
    invariants: Vec<String>,
    reasons: Vec<String>,
    /// The parsed proposal when a block was present at all; the record
    /// arm re-reads it so it stays `None` with the lane.
    proposal: Option<Proposal>,
}

/// Judge one body: parse the proposal block, fail closed on a missing
/// one, and name every rule the verdict bit.
fn judge(body: &str) -> Report {
    match parse_proposal(body) {
        Some(proposal) => {
            let (lane, pillar, invariants) = (
                proposal.lane.as_str(),
                proposal.pillar.clone(),
                proposal.invariants.clone(),
            );
            let (decision, reasons) = match intake_verdict(&proposal) {
                Ok(()) => ("accepted", Vec::new()),
                Err(reasons) => ("rejected", reasons),
            };
            Report {
                decision,
                lane: Some(lane),
                pillars: Some(pillar),
                invariants,
                reasons,
                proposal: Some(proposal),
            }
        }
        None => Report {
            decision: "rejected",
            lane: None,
            pillars: None,
            invariants: Vec::new(),
            reasons: vec!["the body carries no governance-proposal block".to_string()],
            proposal: None,
        },
    }
}

/// Load the factory definition of a checkout; the problems go to stderr
/// (like `spiral factory check`) and the caller exits 2.
fn factory_of(root: &Path) -> Result<Factory, ()> {
    match load_factory(root) {
        Ok((factory, _, _)) => Ok(factory),
        Err(e) => {
            eprintln!("spiral governance: {}", e.errors.join("; "));
            Err(())
        }
    }
}

/// The factory version stamp for appended spans; "unversioned" with a
/// stderr warning when the checkout has no loadable definition, exactly
/// as `spiral ingest` stamps (issue #15, ADR-0001 D9).
fn version_stamped(root: &Path) -> String {
    match load_factory(root) {
        Ok((_, _, version)) => version,
        Err(e) => {
            eprintln!(
                "spiral governance: warning: factory files could not be loaded ({}); \
                 stamping spans as {UNVERSIONED:?}",
                e
            );
            UNVERSIONED.to_string()
        }
    }
}

/// `spiral governance intake` — judge one PR body's proposal block, print,
/// and (recorded when armed).
fn intake(input: &[String]) -> i32 {
    let Some(flags) = flags_of(input) else {
        return 2;
    };
    let Some(body_file) = flags.body_file.as_ref() else {
        eprintln!("spiral governance: --body-file requires a value\n\n{USAGE}");
        return 2;
    };
    let body = match std::fs::read_to_string(body_file) {
        Ok(body) => body,
        Err(e) => {
            eprintln!(
                "spiral governance: could not read {}: {e}",
                body_file.display()
            );
            return 2;
        }
    };

    let factory = match factory_of(&flags.root) {
        Ok(factory) => factory,
        Err(()) => return 2,
    };
    let mode = factory
        .governance_intake
        .map(|table| table.mode)
        .unwrap_or(Mode::Off);
    let report = judge(&body);

    // The span append: recorded only under --record, an item to ride
    // and mode != off, so an un-armed intake or a --check read appends
    // nothing and prints — the same division `spiral ci plan` draws
    // between the pure plan and the recorded decision.
    let mut spans_recorded = 0;
    if flags.record && !flags.check && mode != Mode::Off {
        let recordable = match report.proposal.clone() {
            // --record was checked to require --item; holding the item
            // in the same tuple keeps the append arm the only writer.
            Some(proposal) => flags.item.clone().map(|item| (proposal, item)),
            // A body with no block: nothing was parsed, so the span
            // (which names one lane) is never written — the JSON line
            // carries the whole verdict.
            None => {
                eprintln!(
                    "spiral governance: no governance-proposal block in {}; nothing recorded",
                    body_file.display()
                );
                None
            }
        };
        if let Some((proposal, item)) = recordable {
            let verdict = match report.decision {
                "accepted" => Ok(()),
                _ => Err(report.reasons.clone()),
            };
            let store = match TraceStore::open(flags.store.clone().unwrap_or_else(spiral_home)) {
                Ok(store) => store,
                Err(e) => {
                    eprintln!("spiral governance: could not open the trace store: {e}");
                    return 1;
                }
            };
            let span = intake_span(
                &item,
                flags.run,
                &proposal,
                &verdict,
                &run::now_utc(),
                &version_stamped(&flags.root),
            );
            match store.append(&span) {
                // A duplicate is the idempotency guarantee, not a
                // failure (ADR-0001 D4): the span is already in the
                // store.
                Ok(AppendStatus::Appended) => spans_recorded += 1,
                Ok(AppendStatus::Duplicate) => {}
                Ok(AppendStatus::Superseded) => {}
                Err(e) => {
                    eprintln!("spiral governance: could not append the intake span: {e}");
                    return 1;
                }
            }
        }
    }

    println!(
        "{}",
        serde_json::json!({
            "decision": report.decision,
            "lane": report.lane,
            "pillar": report.pillars,
            "invariants": report.invariants,
            "reasons": report.reasons,
            "mode": mode.to_string(),
            "spans_recorded": spans_recorded,
        })
    );

    // The enforcement edge: only a rejection under `on` drives the
    // caller (exit 1); shadow and off leave the decision as data.
    if report.decision == "rejected" && mode == Mode::On {
        return 1;
    }
    0
}

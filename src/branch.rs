//! `spoor branch` — narrative lanes (spec 019).
//!
//! A branch is a labeled lane of scans, not a content fork: there is one
//! real tree, so "merge" is an ordinary scan on main carrying the lane's
//! lineage — no replay, no squashing, no conflicts. Lanes merge into
//! `main` only, and `main` itself can never be merged, abandoned, or
//! purged.

use std::io::Write;
use std::path::Path;

use crate::error::{Error, Result};
use crate::ledger::{Ledger, MAIN_BRANCH};

/// The CLI subcommand, already parsed (cli.rs keeps clap-only concerns).
pub enum BranchCmd {
    List { include_abandoned: bool },
    Start { name: String },
    Switch { name: String },
    Merge { name: String, message: Option<String> },
    Abandon { name: String, yes: bool },
    Purge { name: String, yes: bool },
}

/// `spoor branch [start|switch|merge|abandon|purge] ...`
/// (`jobs` feeds merge's scan; `quiet` still prints command results).
pub fn cmd_branch(
    root: &Path,
    cmd: &BranchCmd,
    jobs: usize,
    json: bool,
    quiet: bool,
) -> Result<i32> {
    let ledger = Ledger::open(root)?;
    match cmd {
        BranchCmd::List { include_abandoned } => list(&ledger, *include_abandoned, json),
        BranchCmd::Start { name } => start(&ledger, name, json),
        BranchCmd::Switch { name } => switch(&ledger, name, json),
        BranchCmd::Merge { name, message } => {
            merge(root, &ledger, name, message.as_deref(), jobs, json, quiet)
        }
        BranchCmd::Abandon { name, yes } => abandon(&ledger, name, *yes, json),
        BranchCmd::Purge { name, yes } => purge(&ledger, name, *yes, json),
    }
}

/// One lane for `spoor branch` output: `main` first, then table rows.
fn list(ledger: &Ledger, include_abandoned: bool, json: bool) -> Result<i32> {
    let current = ledger.current_branch()?;
    let mut lanes: Vec<(String, String, Option<i64>)> = Vec::new(); // (name, state, base)
    lanes.push((MAIN_BRANCH.to_string(), "open".to_string(), None));
    for r in ledger.list_branches()? {
        if r.state == "abandoned" && !include_abandoned {
            continue;
        }
        lanes.push((r.name, r.state, r.base_scan));
    }
    if json {
        let arr: Vec<serde_json::Value> = lanes
            .iter()
            .map(|(name, state, base)| {
                let scans = ledger.lane_scans(name).unwrap_or_default();
                let mut o = serde_json::json!({
                    "name": name,
                    "state": state,
                    "current": *name == current,
                    "scans": scans.len(),
                    "base_scan": base,
                    "tip_scan": scans.last(),
                });
                // Spec 020: the tip scan's message when it has one.
                if let Some(m) = scans
                    .last()
                    .and_then(|t| ledger.scan_row(*t).ok().flatten())
                    .and_then(|r| r.message)
                {
                    o["message"] = serde_json::json!(m);
                }
                o
            })
            .collect();
        println!("{}", serde_json::to_string(&arr)?);
        return Ok(0);
    }
    for (name, state, base) in &lanes {
        let scans = ledger.lane_scans(name)?;
        let marker = if *name == current { '*' } else { ' ' };
        let base = base.map_or("—".to_string(), |b| b.to_string());
        let tip = scans.last().map_or("—".to_string(), |t| t.to_string());
        let n = scans.len();
        // The lane line wears its tip scan's message (spec 020).
        let msg = scans
            .last()
            .and_then(|t| ledger.scan_row(*t).ok().flatten())
            .and_then(|r| r.message)
            .map(|m| format!(" — {}", crate::timeline::message_headline(&m)))
            .unwrap_or_default();
        println!(
            "{marker} {name} — {n} scan{}, base {base}, tip {tip} ({state}){msg}",
            if n == 1 { "" } else { "s" }
        );
    }
    Ok(0)
}

/// `spoor branch start <name>` — fork the narrative at the current scan,
/// switch to the new lane. Any existing lane name (open, merged, or
/// abandoned) is taken: pick a fresh name or purge the abandoned lane.
fn start(ledger: &Ledger, name: &str, json: bool) -> Result<i32> {
    if name.trim().is_empty() {
        return Err(Error::usage("branch name must not be empty"));
    }
    if name == MAIN_BRANCH {
        return Err(Error::usage("lane 'main' always exists"));
    }
    if let Some(r) = ledger.branch_row(name)? {
        let hint = if r.state == "abandoned" {
            " — pick a new name or `spoor branch purge` it first"
        } else {
            ""
        };
        return Err(Error::usage(format!(
            "lane '{name}' already exists ({}){hint}",
            r.state
        )));
    }
    let base = ledger.latest_scan_id()?;
    ledger.create_branch(name, base)?;
    ledger.set_current_branch(name)?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "started": name, "base_scan": base, "current": name,
            }))?
        );
    } else {
        match base {
            Some(b) => println!("started lane '{name}' at scan {b} — now on it"),
            None => println!("started lane '{name}' — now on it"),
        }
    }
    Ok(0)
}

/// `spoor branch switch <name>` — move the working lane. `main` is just a
/// name; merged and abandoned lanes refuse (scans there would be stranded).
fn switch(ledger: &Ledger, name: &str, json: bool) -> Result<i32> {
    if name != MAIN_BRANCH {
        match ledger.branch_row(name)? {
            None => return Err(Error::usage(format!("no lane '{name}'"))),
            Some(r) if r.state == "merged" => {
                return Err(Error::usage(format!(
                    "lane '{name}' is merged — its story is on main"
                )));
            }
            Some(r) if r.state == "abandoned" => {
                return Err(Error::usage(format!("lane '{name}' is abandoned")));
            }
            _ => {}
        }
    }
    ledger.set_current_branch(name)?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({ "current": name }))?
        );
    } else {
        println!("now on '{name}'");
    }
    Ok(0)
}

/// `spoor branch merge <name>` — the payoff. An ordinary scan recorded on
/// main, annotated with the lane's lineage; the lane is marked merged and
/// the current lane ends back on main. Works from any lane.
fn merge(
    root: &Path,
    ledger: &Ledger,
    name: &str,
    message: Option<&str>,
    jobs: usize,
    json: bool,
    quiet: bool,
) -> Result<i32> {
    if name == MAIN_BRANCH {
        return Err(Error::usage("'main' cannot be merged — lanes merge into it"));
    }
    let Some(row) = ledger.branch_row(name)? else {
        return Err(Error::usage(format!("no lane '{name}'")));
    };
    match row.state.as_str() {
        "merged" => return Err(Error::usage(format!("lane '{name}' is already merged"))),
        "abandoned" => {
            return Err(Error::usage(format!(
                "lane '{name}' is abandoned — nothing to merge (`spoor branch purge` deletes its rows)"
            )));
        }
        _ => {}
    }
    let lane = ledger.lane_scans(name)?;
    let (Some(&base), Some(&tip)) = (lane.first(), lane.last()) else {
        return Err(Error::usage(format!(
            "lane '{name}' has no scans to merge — `spoor branch abandon {name}` drops it instead"
        )));
    };
    // The merge window's diff base is the state main's tip scan recorded —
    // "main-tip → tree-now IS the aggregate" (spec 019). Reconstruct it
    // from that scan's checkpoint manifest; a missing checkpoint (write
    // failure or user gc) degrades to the ordinary last-scan → tree-now
    // diff with a note — never a merge failure.
    let mut event_base = None;
    if let Some(tip) = ledger.lane_scans(MAIN_BRANCH)?.last().copied() {
        let ckpts = crate::checkpoint::list(root)?;
        match ckpts.iter().rev().find(|c| c.scan_id == tip) {
            Some(f) => match crate::checkpoint::read_manifest(&f.path) {
                Ok(m) => event_base = Some(crate::manifest::to_tree_state(&m)),
                Err(e) => eprintln!(
                    "note: checkpoint for scan {tip} unreadable ({e}); \
                     merge window covers only unrecorded changes"
                ),
            },
            None => eprintln!(
                "note: no checkpoint for main-tip scan {tip}; \
                 merge window covers only unrecorded changes"
            ),
        }
    }
    // The merge scan is an ordinary scan on main: switch first so it
    // records onto main, annotate its lineage after it commits. Its
    // message defaults to the lineage summary; `-m` overrides it — the
    // merge columns are the machine truth either way (spec 020).
    ledger.set_current_branch(MAIN_BRANCH)?;
    let msg = message
        .map(str::to_string)
        .unwrap_or_else(|| format!("merge of '{name}' (scans {base}–{tip})"));
    let cfg = crate::config::Config::load(&root.join(crate::ledger::SPOOR_DIR))?;
    let run = crate::scan::run_scan(
        root,
        &cfg,
        ledger,
        jobs,
        quiet,
        &crate::scan::ScanRequest {
            trigger: "merge",
            event_base: event_base.as_ref(),
            message: Some(&msg),
        },
    )?;
    ledger.annotate_merge(run.scan_id, name, base, tip)?;
    ledger.set_branch_state(name, "merged")?;
    if json {
        let summary = crate::reconcile_scan::summarize(&run.changes);
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "scan_id": run.scan_id,
                "branch": MAIN_BRANCH,
                "merged_branch": name,
                "merge_base_scan": base,
                "merge_tip_scan": tip,
                "files": run.files,
                "dirs": run.dirs,
                "bytes": run.bytes,
                "warnings": run.warnings,
                "summary": summary.to_json(),
            }))?
        );
    } else if !quiet {
        println!(
            "scan {}: {} files, {} dirs, {} bytes",
            run.scan_id, run.files, run.dirs, run.bytes
        );
        println!("merged lane '{name}' into main — scan {} covers scans {base}–{tip}", run.scan_id);
    }
    Ok(0)
}

/// `spoor branch abandon <name>` — hide a lane everywhere; its scan rows
/// stay in the ledger (the ledger does not lie about what was observed).
/// Asks for confirmation unless --yes. On the abandoned lane? Switch back
/// to main first.
fn abandon(ledger: &Ledger, name: &str, yes: bool, json: bool) -> Result<i32> {
    if name == MAIN_BRANCH {
        return Err(Error::usage("'main' cannot be abandoned"));
    }
    let Some(row) = ledger.branch_row(name)? else {
        return Err(Error::usage(format!("no lane '{name}'")));
    };
    match row.state.as_str() {
        "merged" => {
            return Err(Error::usage(format!(
                "lane '{name}' is merged — its scans are main's merge lineage"
            )));
        }
        "abandoned" => {
            return Err(Error::usage(format!("lane '{name}' is already abandoned")));
        }
        _ => {}
    }
    let n = ledger.lane_scans(name)?.len();
    if !yes {
        eprint!(
            "abandon lane '{name}'? Its {n} scan(s) stay recorded but are hidden \
             from timeline and `spoor branch`. [y/N] "
        );
        std::io::stderr().flush()?;
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "yes") {
            println!("aborted — lane '{name}' untouched");
            return Ok(0);
        }
    }
    if ledger.current_branch()? == name {
        ledger.set_current_branch(MAIN_BRANCH)?;
    }
    ledger.set_branch_state(name, "abandoned")?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "abandoned": name, "scans": n, "current": MAIN_BRANCH,
            }))?
        );
    } else {
        println!(
            "abandoned lane '{name}' — {n} scan(s) hidden \
             (--include-abandoned revives them; `spoor branch purge` deletes for real)"
        );
    }
    Ok(0)
}

/// `spoor branch purge <name>` — DESTRUCTIVE, and the only destructive op:
/// actually delete an abandoned lane's events and scan rows. --yes is
/// required (no interactive fallback — this must be a deliberate flag).
fn purge(ledger: &Ledger, name: &str, yes: bool, json: bool) -> Result<i32> {
    if name == MAIN_BRANCH {
        return Err(Error::usage("'main' cannot be purged"));
    }
    let Some(row) = ledger.branch_row(name)? else {
        return Err(Error::usage(format!("no lane '{name}'")));
    };
    if row.state != "abandoned" {
        return Err(Error::usage(format!(
            "lane '{name}' is {} — only abandoned lanes can be purged \
             (`spoor branch abandon {name}` first)",
            row.state
        )));
    }
    if !yes {
        return Err(Error::usage(format!(
            "purge permanently deletes lane '{name}' and its scan rows — \
             re-run with --yes if that's really what you want"
        )));
    }
    let n = ledger.purge_branch(name)?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "purged": name, "scans_deleted": n,
            }))?
        );
    } else {
        println!("purged lane '{name}' — {n} scan(s) deleted for good");
    }
    Ok(0)
}

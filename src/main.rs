//! spoor — content-addressed directory ledger.
//! main.rs is clap wiring only; logic lives in the modules.

mod apply;
mod branch;
mod canon;
mod checkpoint;
mod cli;
mod compare;
mod config;
mod error;
mod hash;
mod ignore;
mod ingest;
mod journal;
mod ledger;
mod manifest;
mod pairing;
mod plan;
mod quarantine;
mod reconcile_scan;
mod report;
mod rollback;
mod scan;
mod source;
mod stamp;
mod timeline;
mod verify;
mod watch;
mod watchd;

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{CommandFactory, Parser};

use error::{Error, Result};

fn main() {
    let cli = cli::Cli::parse();
    let code = match run(&cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("spoor: {e}");
            e.exit_code()
        }
    };
    std::process::exit(code);
}

fn run(cli: &cli::Cli) -> Result<i32> {
    let jobs = cli.jobs.unwrap_or_else(num_cpus);
    match &cli.command {
        cli::Commands::Init { path, force } => {
            let target = match path {
                Some(p) => p.clone(),
                None => cli.root.clone().unwrap_or(std::env::current_dir()?),
            };
            scan::cmd_init(&target, *force)
        }
        cli::Commands::Scan {
            exit_code,
            rebuild,
            message,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            scan::cmd_scan(
                &root,
                &scan::ScanOpts {
                    jobs,
                    json: cli.json,
                    quiet: cli.quiet,
                    exit_code: *exit_code,
                    rebuild: *rebuild,
                    message: message.clone(),
                },
            )
        }
        cli::Commands::Note { scan, message } => {
            let root = resolve_root(cli.root.as_deref())?;
            scan::cmd_note(&root, scan, message.as_deref(), cli.json)
        }
        cli::Commands::Status => {
            let root = resolve_root(cli.root.as_deref())?;
            scan::cmd_status(&root, jobs, cli.json, cli.quiet)
        }
        cli::Commands::Log { since, path } => {
            let root = resolve_root(cli.root.as_deref())?;
            ledger::cmd_log(&root, since.as_deref(), path.as_deref(), cli.json)
        }
        cli::Commands::Timeline {
            path,
            since,
            until,
            net,
            include_meta,
            no_collapse,
            all,
            show_empty,
            no_corroborate,
            branch,
            expand_merges,
            include_abandoned,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            timeline::cmd_timeline(
                &root,
                &timeline::TimelineOpts {
                    path: path.clone(),
                    since: since.clone(),
                    until: until.clone(),
                    net: *net,
                    include_meta: *include_meta,
                    no_collapse: *no_collapse,
                    all: *all,
                    show_empty: *show_empty,
                    no_corroborate: *no_corroborate,
                    branch: branch.clone(),
                    expand_merges: *expand_merges,
                    include_abandoned: *include_abandoned,
                    json: cli.json,
                },
            )
        }
        cli::Commands::Branch {
            action,
            include_abandoned,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            let cmd = match action {
                None => branch::BranchCmd::List {
                    include_abandoned: *include_abandoned,
                },
                Some(cli::BranchAction::Start { name }) => {
                    branch::BranchCmd::Start { name: name.clone() }
                }
                Some(cli::BranchAction::Switch { name }) => {
                    branch::BranchCmd::Switch { name: name.clone() }
                }
                Some(cli::BranchAction::Merge { name, message }) => {
                    branch::BranchCmd::Merge {
                        name: name.clone(),
                        message: message.clone(),
                    }
                }
                Some(cli::BranchAction::Abandon { name, yes }) => branch::BranchCmd::Abandon {
                    name: name.clone(),
                    yes: *yes,
                },
                Some(cli::BranchAction::Purge { name, yes }) => branch::BranchCmd::Purge {
                    name: name.clone(),
                    yes: *yes,
                },
            };
            branch::cmd_branch(&root, &cmd, jobs, cli.json, cli.quiet)
        }
        cli::Commands::Checkpoints => {
            let root = resolve_root(cli.root.as_deref())?;
            checkpoint::cmd_checkpoints(&root, cli.json)
        }
        cli::Commands::Gc {
            tombstones_older_than,
            checkpoints_older_than,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            ledger::cmd_gc(
                &root,
                tombstones_older_than.as_deref(),
                checkpoints_older_than.as_deref(),
                cli.json,
            )
        }
        cli::Commands::Stamp {
            output,
            format,
            include_content: _,
            manifest_only,
            no_chunks,
            label,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            stamp::cmd_stamp(
                &root,
                output,
                &stamp::StampOpts {
                    format: *format,
                    manifest_only: *manifest_only,
                    no_chunks: *no_chunks,
                    label: label.clone(),
                },
                cli.quiet,
            )
        }
        cli::Commands::Manifest {
            output,
            no_chunks,
            label,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            manifest::cmd_manifest(&root, output.as_deref(), *no_chunks, label.as_deref())
        }
        cli::Commands::Verify { source } => {
            let root = resolve_root(cli.root.as_deref())?;
            verify::cmd_verify(&root, source, jobs, cli.json, cli.quiet)
        }
        cli::Commands::Compare {
            baseline,
            target,
            format,
            similarity_threshold,
            content_only,
            no_multipart,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            compare::cmd_compare(
                &root,
                baseline,
                target,
                &compare::CompareCmdOpts {
                    format: *format,
                    threshold: *similarity_threshold,
                    content_only: *content_only,
                    no_multipart: *no_multipart,
                    jobs,
                    json: cli.json,
                },
            )
        }
        cli::Commands::Plan {
            target,
            to,
            output,
            conflict_policy,
            no_multipart,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            plan::cmd_plan(
                &root,
                target,
                to,
                output.as_deref(),
                &plan::PlanCmdOpts {
                    conflict_policy: conflict_policy.clone(),
                    no_multipart: *no_multipart,
                    jobs,
                    json: cli.json,
                },
            )
        }
        cli::Commands::Apply {
            plan,
            yes,
            skip_blocked,
        } => apply::cmd_apply(
            plan,
            &apply::ApplyOpts {
                yes: *yes,
                skip_blocked: *skip_blocked,
                json: cli.json,
            },
        ),
        cli::Commands::Rollback { journal, force } => {
            let root = resolve_root(cli.root.as_deref())?;
            rollback::cmd_rollback(&root, journal, *force, cli.json)
        }
        cli::Commands::Watch {
            daemon,
            stop,
            status,
            debounce_ms,
            daemon_child,
        } => {
            let root = resolve_root(cli.root.as_deref())?;
            watch::cmd_watch(
                &root,
                *daemon && !*daemon_child,
                *stop,
                *status,
                *debounce_ms,
                cli.json,
                cli.quiet,
            )
        }
        cli::Commands::Completion { shell } => {
            let mut cmd = cli::Cli::command();
            let name = cmd.get_name().to_string();
            let mut buf = Vec::new();
            clap_complete::generate(*shell, &mut cmd, name, &mut buf);
            std::io::stdout().write_all(&buf)?;
            Ok(0)
        }
    }
}

/// `--root` given: canonicalize it. Otherwise walk up from cwd to the nearest
/// directory containing `.spoor/` (or a not-yet-migrated `.cairn/`); fall
/// back to cwd (commands that need a ledger will error clearly there).
/// A resolved root carrying `.cairn/` is renamed to `.spoor/` in place
/// (spec 017); a root with both is a hard conflict.
fn resolve_root(given: Option<&Path>) -> Result<PathBuf> {
    let root = if let Some(p) = given {
        p.canonicalize().map_err(|e| {
            Error::usage(format!("--root {}: {e}", p.display()))
        })?
    } else {
        let cwd = std::env::current_dir()?;
        match cwd.ancestors().find(|anc| {
            anc.join(ledger::SPOOR_DIR).is_dir() || anc.join(ledger::LEGACY_DIR).is_dir()
        }) {
            Some(anc) => anc.to_path_buf(),
            None => cwd,
        }
    };
    ledger::migrate_state_dir(&root)?;
    Ok(root)
}

fn num_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

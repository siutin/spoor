//! clap command/flag definitions (spec 001).

use std::path::PathBuf;

use clap::{ArgGroup, Parser, Subcommand};

use crate::report::ReportFormat;
use crate::stamp::StampFormat;

#[derive(Parser)]
#[command(
    name = "spoor",
    version,
    about = "Content-addressed directory ledger — hash is identity, path is a time-varying attribute"
)]
pub struct Cli {
    /// Tree root (default: cwd, walked up to nearest `.spoor/`).
    #[arg(long, global = true, value_name = "PATH")]
    pub root: Option<PathBuf>,

    /// Machine-readable JSON on stdout; human log on stderr.
    #[arg(long, global = true)]
    pub json: bool,

    /// Errors only.
    #[arg(long, global = true)]
    pub quiet: bool,

    /// Hashing parallelism (default: num cpus).
    #[arg(long, global = true, value_name = "N")]
    pub jobs: Option<usize>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Create `.spoor/` in [path] (default cwd) and run the initial scan.
    Init {
        path: Option<PathBuf>,
        /// Re-initialize, preserving journal/ and quarantine/.
        #[arg(long)]
        force: bool,
    },

    /// Full scan: rehash every file, update the ledger, append events.
    Scan {
        /// Exit 1 when any change was detected (for scripting).
        #[arg(long)]
        exit_code: bool,
        /// Rebuild the ledger from scratch (loses event history).
        #[arg(long)]
        rebuild: bool,
        /// Record a message on the scan (spec 020): the owner's annotation,
        /// stored verbatim — one line or multiline.
        #[arg(short = 'm', long, value_name = "MSG")]
        message: Option<String>,
    },

    /// Read or set a scan's message — the annotation layer (spec 020).
    /// Bare `spoor note <scan>` prints it; `-m` sets/replaces it (""
    /// clears). `<scan>` resolves like timeline's --since/--until.
    Note {
        /// Scan id (or date/datetime prefix → nearest scan).
        scan: String,
        /// Message text; "" clears it.
        #[arg(short = 'm', long, value_name = "MSG")]
        message: Option<String>,
    },

    /// Read-only diff of the live tree against the ledger.
    /// Exit 1 when differences are found.
    Status,

    /// Event history from the ledger.
    Log {
        /// Only events at/after this time (epoch seconds or RFC3339).
        #[arg(long, value_name = "TS")]
        since: Option<String>,
        /// Only events under this path prefix.
        #[arg(long, value_name = "PREFIX")]
        path: Option<String>,
    },

    /// Chronological windowed history: one section per scan (spec 012).
    /// Event lines carry the file's own mtime (`MM-DD HH:MM` local) —
    /// for a pure move that's the content's last write, not when the
    /// move happened (spec 015).
    Timeline {
        /// Only events whose path (or old_path, for moves) is under this
        /// prefix; summary counts reflect the filtered set.
        #[arg(long, value_name = "PREFIX")]
        path: Option<String>,
        /// First window: scan id or ISO date/datetime prefix (nearest
        /// scan, earlier wins on ties).
        #[arg(long, value_name = "SCAN|ISO")]
        since: Option<String>,
        /// Last window (same resolution as --since).
        #[arg(long, value_name = "SCAN|ISO")]
        until: Option<String>,
        /// Collapse redundant per-path sequences in each window
        /// (create+delete cancels, A→B→C shows as A→C, modify-after-create
        /// folds). Off by default — the raw record is the truth.
        #[arg(long)]
        net: bool,
        /// Include `meta` (mtime-only) events in listing and counts.
        #[arg(long)]
        include_meta: bool,
        /// List every move event — don't collapse dir moves into
        /// `(dir, N entries)` lines.
        #[arg(long)]
        no_collapse: bool,
        /// Print all event lines per window (default caps at 50).
        #[arg(long)]
        all: bool,
        /// Print a `no changes` line for scans with no events.
        #[arg(long)]
        show_empty: bool,
        /// Don't corroborate hash-changed moves against checkpoint chunk
        /// data — show the recorded events raw (spec 014).
        #[arg(long)]
        no_corroborate: bool,
        /// Show this lane's windows instead of main's (spec 019).
        #[arg(long, value_name = "NAME")]
        branch: Option<String>,
        /// After each merge window, print the merged lane's own windows
        /// indented as a sub-section (spec 019).
        #[arg(long)]
        expand_merges: bool,
        /// Also show abandoned lanes' windows (spec 019 forensic case;
        /// required to view an abandoned lane with --branch).
        #[arg(long)]
        include_abandoned: bool,
    },

    /// Narrative lanes for scans (spec 019): branches fork the history,
    /// not the tree. Bare `spoor branch` lists lanes.
    Branch {
        #[command(subcommand)]
        action: Option<BranchAction>,
        /// Show abandoned lanes too (list only — they are hidden by default).
        #[arg(long)]
        include_abandoned: bool,
    },

    /// List scan checkpoints (scan id, timestamp, entry count, size on disk).
    Checkpoints,

    /// Garbage-collect tombstoned entries and old checkpoints (always opt-in).
    Gc {
        /// Remove tombstones older than this duration (e.g. 30d, 12h, 1d12h).
        #[arg(long, value_name = "DUR")]
        tombstones_older_than: Option<String>,
        /// Remove checkpoints older than this duration (e.g. 30d, 12h, 1d12h).
        #[arg(long, value_name = "DUR")]
        checkpoints_older_than: Option<String>,
    },

    /// Export the current ledger state as a snapshot bundle with embedded
    /// manifest.json.
    #[command(group = ArgGroup::new("content_mode").args(["include_content", "manifest_only"]))]
    Stamp {
        /// Output bundle path (`.spoor.tar.zst`, `.zip`, or manifest file).
        output: PathBuf,
        /// Bundle format (default: inferred from output extension).
        #[arg(long, value_enum)]
        format: Option<StampFormat>,
        /// Include file contents (default).
        #[arg(long)]
        include_content: bool,
        /// Write a bare manifest.json (compare-only, no contents).
        #[arg(long)]
        manifest_only: bool,
        /// Omit FastCDC chunk maps from the manifest.
        #[arg(long)]
        no_chunks: bool,
        /// Root label recorded in the manifest.
        #[arg(long)]
        label: Option<String>,
    },

    /// Emit the current ledger state as manifest.json (stdout or -o file).
    Manifest {
        /// Write to file instead of stdout.
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
        #[arg(long)]
        no_chunks: bool,
        /// Root label recorded in the manifest.
        #[arg(long)]
        label: Option<String>,
    },

    /// Rehash tree/archive contents and check against its manifest.
    /// Reports per-entry OK/HASH_MISMATCH/MISSING/EXTRA; exit 1 on failure.
    Verify {
        /// dir | archive file | manifest.json | ledger:<path> | checkpoint:<ref>
        source: String,
    },

    /// Compare two tree sources; exit 0 if identical, 1 on any difference.
    Compare {
        /// Baseline source (dir | archive | manifest.json | ledger:<path> |
        /// checkpoint:<ref>).
        baseline: String,
        /// Target source.
        target: String,
        /// Report format (default: table; --json selects json).
        #[arg(long, value_enum)]
        format: Option<ReportFormat>,
        /// Minimum chunk-overlap score for MOVED_MODIFIED (default 0.5).
        #[arg(long, value_name = "F")]
        similarity_threshold: Option<f64>,
        /// Content-only diff: metadata-only MODIFIED entries (mode/mtime/
        /// uid/gid/xattrs) report as UNCHANGED, counted in the summary's
        /// meta_differences. Hash/type/target changes still report.
        #[arg(long)]
        content_only: bool,
        /// Treat name-1-001.zip literally — don't resolve Drive-style
        /// split-export groups (stem-seq-001.zip + -002.zip …).
        #[arg(long)]
        no_multipart: bool,
    },

    /// Generate a reconciliation plan converging <target-dir> toward the
    /// desired source. Read-only; exit 1 when the plan is non-empty.
    Plan {
        /// Directory to converge (live tree).
        target: PathBuf,
        /// Desired state: dir | archive | manifest.json | ledger:<path> |
        /// checkpoint:<ref> (checkpoints carry no content — RESTOREs block).
        #[arg(long, value_name = "SOURCE")]
        to: String,
        /// Plan file output (default ./spoor-plan-<ts>.json).
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Conflict policy (default: config reconcile.conflict_policy).
        #[arg(long, value_name = "POLICY")]
        conflict_policy: Option<String>,
        /// Treat name-1-001.zip literally — don't resolve Drive-style
        /// split-export groups (stem-seq-001.zip + -002.zip …).
        #[arg(long)]
        no_multipart: bool,
    },

    /// Execute a plan file under the write-ahead journal.
    /// Default is interactive: each op is printed and confirmed.
    Apply {
        /// Plan file produced by `spoor plan`.
        plan: PathBuf,
        /// Execute non-interactively.
        #[arg(long)]
        yes: bool,
        /// Skip RESTORE ops with no content source (else apply refuses).
        #[arg(long)]
        skip_blocked: bool,
    },

    /// Replay the inverse ops of an apply journal, newest first.
    Rollback {
        /// Journal id (file stem in .spoor/journal/) or "latest".
        journal: String,
        /// Quarantine divergent files instead of refusing the rollback.
        #[arg(long)]
        force: bool,
    },

    /// Record exact move pairs + change hints via inotify (P4).
    /// Scan remains authoritative; watch only refines attribution.
    Watch {
        /// Run in the background (.spoor/watch.pid, log .spoor/watch.log).
        #[arg(long)]
        daemon: bool,
        /// Stop the running watcher.
        #[arg(long)]
        stop: bool,
        /// Report watcher status (exit 1 when not running).
        #[arg(long)]
        status: bool,
        /// Cookie-pairing window in milliseconds.
        #[arg(long, value_name = "MS", default_value = "100", hide = true)]
        debounce_ms: u64,
        /// Internal: daemon child entry point.
        #[arg(long, hide = true)]
        daemon_child: bool,
    },

    /// Print shell completions on stdout.
    Completion {
        /// bash | zsh | fish | elvish | powershell
        shell: clap_complete::Shell,
    },
}

#[derive(Subcommand)]
pub enum BranchAction {
    /// Create a lane at the current position and switch to it.
    /// Errors if the name is taken — even by an abandoned lane.
    Start { name: String },
    /// Switch the current lane (`main` is just a name).
    Switch { name: String },
    /// Merge a lane into main: performs a fresh scan recorded on main,
    /// annotated with the lane's lineage; the lane is marked merged and
    /// the current lane returns to main. Works from any lane.
    Merge {
        name: String,
        /// Message for the merge scan (spec 020) — overrides the
        /// auto-generated `merge of '<lane>' (scans A–B)`.
        #[arg(short = 'm', long, value_name = "MSG")]
        message: Option<String>,
    },
    /// Hide a lane everywhere — its scans stay recorded but invisible
    /// (the ledger does not lie). Asks for confirmation unless --yes.
    Abandon {
        name: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// DESTRUCTIVE — the one destructive op: actually delete an abandoned
    /// lane's scan rows and events. Only works on abandoned lanes and
    /// always requires --yes.
    Purge {
        name: String,
        /// Required; there is no interactive path.
        #[arg(long)]
        yes: bool,
    },
}

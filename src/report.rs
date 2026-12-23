//! Compare report renderers: table (terminal default), json (spec 004
//! schema), markdown (for attaching to issues/email).

use serde::Serialize;

use crate::compare::{Bucket, CmpEntry, CompareReport};
use crate::error::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ReportFormat {
    Table,
    Json,
    Markdown,
}

// ---------- JSON ----------

#[derive(Serialize)]
struct JsonSummary {
    unchanged: usize,
    modified: usize,
    moved: usize,
    moved_modified: usize,
    gone: usize,
    introduced: usize,
    ambiguous: usize,
    meta_differences: usize,
}

#[derive(Serialize)]
struct JsonEntry<'a> {
    bucket: &'static str,
    #[serde(rename = "type")]
    etype: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash_from: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash_to: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    similarity: Option<f64>,
    #[serde(skip_serializing_if = "is_false")]
    meta_only: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    meta_fields: &'a Vec<&'static str>,
    #[serde(skip_serializing_if = "is_false")]
    dir_aggregate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    candidates_from: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    candidates_to: &'a Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_target: &'a Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize)]
struct JsonReport<'a> {
    baseline: &'a str,
    target: &'a str,
    generated_at: String,
    summary: JsonSummary,
    entries: Vec<JsonEntry<'a>>,
}

fn summary_of(report: &CompareReport) -> JsonSummary {
    JsonSummary {
        unchanged: report.count(Bucket::Unchanged),
        modified: report.count(Bucket::Modified),
        moved: report.count(Bucket::Moved),
        moved_modified: report.count(Bucket::MovedModified),
        gone: report.count(Bucket::Gone),
        introduced: report.count(Bucket::Introduced),
        ambiguous: report.count(Bucket::Ambiguous),
        meta_differences: report.meta_differences(),
    }
}

/// Spec-004 JSON schema. Deterministic except `generated_at`.
pub fn render_json(
    report: &CompareReport,
    baseline: &str,
    target: &str,
    generated_at: &str,
) -> Result<String> {
    let r = JsonReport {
        baseline,
        target,
        generated_at: generated_at.to_string(),
        summary: summary_of(report),
        entries: report
            .entries
            .iter()
            .map(|e| JsonEntry {
                bucket: e.bucket.as_str(),
                etype: e.etype.as_str(),
                path: &e.path,
                from: &e.from,
                to: &e.to,
                hash: &e.hash,
                hash_from: &e.hash_from,
                hash_to: &e.hash_to,
                similarity: e.similarity,
                meta_only: e.meta_only,
                meta_fields: &e.meta_fields,
                dir_aggregate: e.dir_aggregate,
                files: e.files,
                candidates_from: &e.candidates_from,
                candidates_to: &e.candidates_to,
                link_target: &e.link_target,
            })
            .collect(),
    };
    Ok(serde_json::to_string_pretty(&r)?)
}

// ---------- shared human rendering ----------

/// One-line description of a record for table/markdown.
fn describe(e: &CmpEntry) -> String {
    match e.bucket {
        Bucket::Unchanged => e.path.clone().unwrap_or_default(),
        Bucket::Modified => {
            let p = e.path.as_deref().unwrap_or("");
            if e.meta_only {
                format!("{p} (meta: {})", e.meta_fields.join(","))
            } else {
                p.to_string()
            }
        }
        Bucket::Moved => {
            let (f, t) = (e.from.as_deref().unwrap_or(""), e.to.as_deref().unwrap_or(""));
            if e.dir_aggregate {
                format!("{f} → {t} ({} files)", e.files.unwrap_or(0))
            } else {
                format!("{f} → {t}")
            }
        }
        Bucket::MovedModified => {
            let (f, t) = (e.from.as_deref().unwrap_or(""), e.to.as_deref().unwrap_or(""));
            format!("{f} → {t} (similarity {:.3})", e.similarity.unwrap_or(0.0))
        }
        Bucket::Gone | Bucket::Introduced => e.path.clone().unwrap_or_default(),
        Bucket::Ambiguous => format!(
            "{:?} → {:?}",
            e.candidates_from, e.candidates_to
        ),
    }
}

const BUCKET_ORDER: [Bucket; 7] = [
    Bucket::Unchanged,
    Bucket::Modified,
    Bucket::Moved,
    Bucket::MovedModified,
    Bucket::Gone,
    Bucket::Introduced,
    Bucket::Ambiguous,
];

fn bucket_label(b: Bucket) -> &'static str {
    match b {
        Bucket::Unchanged => "UNCHANGED",
        Bucket::Modified => "MODIFIED",
        Bucket::Moved => "MOVED",
        Bucket::MovedModified => "MOVED_MODIFIED",
        Bucket::Gone => "GONE",
        Bucket::Introduced => "INTRODUCED",
        Bucket::Ambiguous => "AMBIGUOUS",
    }
}

/// Terminal table: summary counts first, then per-bucket detail.
/// UNCHANGED detail is suppressed (usually the large majority).
/// `content_only` notes the compare mode in the header (spec 011 F3).
pub fn render_table(
    report: &CompareReport,
    baseline: &str,
    target: &str,
    content_only: bool,
) -> String {
    let mut s = String::new();
    s.push_str(&format!("baseline: {baseline}\ntarget:   {target}\n"));
    if content_only {
        s.push_str("mode:     content-only\n");
    }
    s.push('\n');
    let sum = summary_of(report);
    let counts = [
        sum.unchanged,
        sum.modified,
        sum.moved,
        sum.moved_modified,
        sum.gone,
        sum.introduced,
        sum.ambiguous,
    ];
    for (b, n) in BUCKET_ORDER.iter().zip(counts) {
        s.push_str(&format!("  {:<15} {:>6}\n", bucket_label(*b), n));
    }
    for b in BUCKET_ORDER.iter().skip(1) {
        let rows: Vec<&CmpEntry> = report
            .entries
            .iter()
            .filter(|e| e.bucket == *b)
            .collect();
        if rows.is_empty() {
            continue;
        }
        s.push('\n');
        s.push_str(&format!("{}:\n", bucket_label(*b)));
        for e in rows {
            s.push_str(&format!("  {}\n", describe(e)));
        }
    }
    s
}

/// Markdown document: same content, structured for pasting into issues.
pub fn render_markdown(
    report: &CompareReport,
    baseline: &str,
    target: &str,
    content_only: bool,
) -> String {
    let mut s = String::new();
    s.push_str("# spoor compare\n\n");
    s.push_str(&format!(
        "- **baseline:** `{baseline}`\n- **target:** `{target}`\n"
    ));
    if content_only {
        s.push_str("- **mode:** content-only\n");
    }
    s.push('\n');
    s.push_str("| bucket | count |\n|---|---:|\n");
    let sum = summary_of(report);
    let counts = [
        sum.unchanged,
        sum.modified,
        sum.moved,
        sum.moved_modified,
        sum.gone,
        sum.introduced,
        sum.ambiguous,
    ];
    for (b, n) in BUCKET_ORDER.iter().zip(counts) {
        s.push_str(&format!("| {} | {} |\n", bucket_label(*b), n));
    }
    for b in BUCKET_ORDER.iter().skip(1) {
        let rows: Vec<&CmpEntry> = report
            .entries
            .iter()
            .filter(|e| e.bucket == *b)
            .collect();
        if rows.is_empty() {
            continue;
        }
        s.push_str(&format!("\n## {}\n\n", bucket_label(*b)));
        for e in rows {
            s.push_str(&format!("- `{}`\n", describe(e)));
        }
    }
    s
}

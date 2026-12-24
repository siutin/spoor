//! `.spoor/config.toml` handling.

use std::path::Path;

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::hash::Tier;

pub const CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Content hash algorithm. Only "blake3" is supported.
    pub hash_algo: String,
    /// Similarity threshold for move+edit detection (P2; recorded here).
    pub similarity_threshold: f64,
    /// gitignore-style globs excluded from scanning. `.spoor` and `.git`
    /// are always ignored.
    pub ignore: Vec<String>,
    /// Compressed-size cap for canonical zip hashing in bytes (spec 016):
    /// zips above it hash as raw bytes. 0 disables canonical hashing.
    pub canonical_max_size: u64,
    pub cdc: CdcConfig,
    pub reconcile: ReconcileConfig,
    pub watcher: WatcherConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CdcConfig {
    /// Tiered FastCDC parameters, ordered by `max_file_size`.
    /// `max_file_size: null` marks the catch-all top tier.
    /// P1 locks these to the spec table (manifest interop); overrides are rejected.
    pub tiers: Vec<Tier>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ReconcileConfig {
    pub conflict_policy: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct WatcherConfig {
    pub excludes: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            hash_algo: "blake3".to_string(),
            similarity_threshold: 0.5,
            ignore: Vec::new(),
            canonical_max_size: 512 * 1024 * 1024,
            cdc: CdcConfig::default(),
            reconcile: ReconcileConfig::default(),
            watcher: WatcherConfig::default(),
        }
    }
}

impl Default for CdcConfig {
    fn default() -> Self {
        CdcConfig {
            tiers: vec![Tier::S, Tier::L],
        }
    }
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        ReconcileConfig {
            conflict_policy: "keep-both".to_string(),
        }
    }
}


/// The config file written by `spoor init`.
pub const DEFAULT_CONFIG_TOML: &str = r#"# spoor configuration
# Content hash algorithm (only "blake3" supported).
hash_algo = "blake3"

# Similarity threshold for move+edit detection.
similarity_threshold = 0.5

# gitignore-style globs excluded from scanning (".spoor" and ".git" are
# always ignored).
ignore = []

# Compressed-size cap (bytes) for canonical zip hashing: zips above it
# hash as raw bytes; 0 disables canonical hashing entirely.
canonical_max_size = 536870912

# Conflict resolution default for `spoor plan`/`apply` (P3).
[reconcile]
conflict_policy = "keep-both"

# Paths excluded from the watcher daemon (P4).
[watcher]
excludes = []
"#;

impl Config {
    /// Load `.spoor/config.toml`; missing file yields defaults.
    pub fn load(state_dir: &Path) -> Result<Config> {
        let path = state_dir.join(CONFIG_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let cfg: Config = toml::from_str(&text).map_err(|e| {
                    Error::usage(format!("{}: {e}", path.display()))
                })?;
                if cfg.hash_algo != "blake3" {
                    return Err(Error::usage(format!(
                        "unsupported hash_algo {:?} in {} (only \"blake3\")",
                        cfg.hash_algo,
                        path.display()
                    )));
                }
                if cfg.cdc.tiers != vec![Tier::S, Tier::L] {
                    return Err(Error::usage(
                        "[[cdc.tiers]] overrides are locked in P1; \
                         the spec tier table is required for manifest interop",
                    ));
                }
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }
}

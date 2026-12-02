//! `[live]`, `[gates]`, and `[build]` settings from `evo.toml` (RFC 0006, RFC 0004).
//!
//! These settings come only from `evo.toml` and deployment config, never from source
//! that a mutation can touch. Unknown keys in `[live]` are an error, so a typo can't
//! silently fall back to a default (fail closed).

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};

/// Where a process runs (RFC 0002 `origin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Dev,
    Test,
    Ci,
    Staging,
    Prod,
    Sandbox,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Dev => "dev",
            Origin::Test => "test",
            Origin::Ci => "ci",
            Origin::Staging => "staging",
            Origin::Prod => "prod",
            Origin::Sandbox => "sandbox",
        }
    }

    /// Staging and prod require signed promotion records (RFC 0006, check 5).
    pub fn requires_signature(self) -> bool {
        matches!(self, Origin::Staging | Origin::Prod)
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A promotion gate (RFC 0004).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Gate {
    Human,
    Tests,
    Auto,
}

/// Every setting the live-swap machinery reads.
#[derive(Debug, Clone)]
pub struct LiveConfig {
    /// Origins whose processes accept swaps. Default: `[dev]`.
    pub origins: BTreeSet<Origin>,
    /// The read-only promotion source: a directory (HTTPS is not implemented yet).
    pub source: Option<PathBuf>,
    /// Keys whose signatures make a promotion record valid in staging and prod.
    pub trust: Vec<VerifyingKey>,
    pub probation: Duration,
    pub invariant_sampling: f64,
    pub max_draining: usize,
    pub retain_warm: usize,
    pub auto_revert: bool,
    /// Gate opted into per gene in `[gates]` (RFC 0004). `human` is always allowed.
    pub gates: BTreeMap<String, Gate>,
    /// `[build] frozen = true`.
    pub frozen: bool,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig {
            origins: BTreeSet::from([Origin::Dev]),
            source: None,
            trust: Vec::new(),
            probation: Duration::from_secs(30 * 60),
            invariant_sampling: 0.01,
            max_draining: 4,
            retain_warm: 1,
            auto_revert: true,
            gates: BTreeMap::new(),
            frozen: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "evo.toml: {}", self.0)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawLive {
    origins: Option<Vec<Origin>>,
    source: Option<String>,
    trust: Option<Vec<String>>,
    probation: Option<String>,
    invariant_sampling: Option<f64>,
    max_draining: Option<usize>,
    retain_warm: Option<usize>,
    auto_revert: Option<bool>,
}

#[derive(Deserialize, Default)]
struct RawBuild {
    #[serde(default)]
    frozen: bool,
}

#[derive(Deserialize, Default)]
struct RawFile {
    #[serde(default)]
    live: Option<RawLive>,
    #[serde(default)]
    gates: BTreeMap<String, Gate>,
    #[serde(default)]
    build: Option<RawBuild>,
}

impl LiveConfig {
    /// Parses `evo.toml` text. Relative `source` and `trust` paths resolve against `base`
    /// (the directory that holds `evo.toml`). Other tables are ignored.
    pub fn from_toml(text: &str, base: &Path) -> Result<Self, ConfigError> {
        let raw: toml::Value = text.parse().map_err(|e| ConfigError(format!("{e}")))?;
        let mut file = toml::Table::new();
        if let toml::Value::Table(table) = raw {
            for key in ["live", "gates", "build"] {
                if let Some(value) = table.get(key) {
                    file.insert(key.to_string(), value.clone());
                }
            }
        }
        let file: RawFile = toml::Value::Table(file)
            .try_into()
            .map_err(|e| ConfigError(format!("{e}")))?;
        let mut config = LiveConfig {
            gates: file.gates,
            frozen: file.build.unwrap_or_default().frozen,
            ..LiveConfig::default()
        };
        let live = file.live.unwrap_or_default();
        if let Some(origins) = live.origins {
            config.origins = origins.into_iter().collect();
        }
        config.source = live.source.map(|s| base.join(s));
        for path in live.trust.unwrap_or_default() {
            config.trust.push(read_public_key(&base.join(&path))?);
        }
        if let Some(text) = live.probation {
            config.probation = parse_duration(&text)?;
        }
        if let Some(rate) = live.invariant_sampling {
            if !(0.0..=1.0).contains(&rate) {
                return Err(ConfigError(format!(
                    "invariant_sampling must be between 0 and 1, not {rate}"
                )));
            }
            config.invariant_sampling = rate;
        }
        if let Some(n) = live.max_draining {
            config.max_draining = n;
        }
        if let Some(n) = live.retain_warm {
            config.retain_warm = n;
        }
        if let Some(on) = live.auto_revert {
            config.auto_revert = on;
        }
        Ok(config)
    }

    /// The gates whose approval check 4 accepts for `gene` in a process at `origin`.
    /// `human` is always allowed; `tests` and `auto` only when `[gates]` opts the gene
    /// in; `auto` never in prod (RFC 0004).
    pub fn allowed_gates(&self, gene: &str, origin: Origin) -> BTreeSet<Gate> {
        let mut gates = BTreeSet::from([Gate::Human]);
        if let Some(&gate) = self.gates.get(gene) {
            gates.insert(gate);
        }
        if origin == Origin::Prod {
            gates.remove(&Gate::Auto);
        }
        gates
    }
}

/// A trust key file: the 32-byte Ed25519 public key as 64 hex digits.
pub fn read_public_key(path: &Path) -> Result<VerifyingKey, ConfigError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| ConfigError(format!("trust key {}: {e}", path.display())))?;
    parse_public_key(text.trim()).ok_or_else(|| {
        ConfigError(format!(
            "trust key {}: not a hex Ed25519 key",
            path.display()
        ))
    })
}

pub(crate) fn parse_public_key(hex: &str) -> Option<VerifyingKey> {
    let bytes: [u8; 32] = crate::live::record::from_hex(hex)?.try_into().ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

/// `"30 min"`, `"90 s"`, `"2 h"`, `"500 ms"`.
pub fn parse_duration(text: &str) -> Result<Duration, ConfigError> {
    let bad = || ConfigError(format!("not a duration: {text:?} (write e.g. \"30 min\")"));
    let (number, unit) = text.trim().split_once(' ').ok_or_else(bad)?;
    let n = u64::from_str(number.trim()).map_err(|_| bad())?;
    let seconds = match unit.trim() {
        "ms" => return Ok(Duration::from_millis(n)),
        "s" => n,
        "min" => n * 60,
        "h" => n * 3600,
        _ => return Err(bad()),
    };
    Ok(Duration::from_secs(seconds))
}

//! The `node` runtime backend. node's version index is too rich for the
//! declarative TOML schema (nested `lts` codenames, latest-first ordering),
//! so it is a bespoke Rust resolver, in the same lane as `go` (§3.2 of the
//! design).
//!
//! ## Version index
//!
//! `GET https://nodejs.org/dist/index.json` returns an array of objects
//! `{ "version": "v24.16.0", "lts": false | "Iron" | "Hydrogen" | …,
//! "files": [...] }`, ordered newest-first. The LTS codenames are derived
//! from this index, never hardcoded.
//!
//! ## Resolution
//!
//! - full `24.16.0`  → validated against the index.
//! - partial `24` / `24.5` → highest `24.x.y` / `24.5.y` in the index.
//! - `lts`           → most recent entry with `lts != false`.
//! - `lts-<name>` / `lts/<name>` → most recent entry for that codename
//!   (case-insensitive).
//! - `latest` / `node` → the first (newest) entry.
//!
//! ## Asset
//!
//! Download `node-v{full}-{os}-{arch}.tar.gz` from
//! `https://nodejs.org/dist/v{full}/`, verify against the per-release
//! combined `SHASUMS256.txt`. node's arch tokens: `amd64`→`x64`,
//! `arm64`→`arm64`; OS tokens `linux`/`darwin` pass through. We take the
//! `.tar.gz` (not `.tar.xz`) because the engine already extracts gzip.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::backends::toml_backend::{extract_checksum, ChecksumStyle};
use crate::backends::Backend;
use crate::engine::{http, Artifact, EngineError, Target};

const INDEX_URL: &str = "https://nodejs.org/dist/index.json";
const DIST_BASE: &str = "https://nodejs.org/dist";

pub struct Node;

impl Backend for Node {
    fn name(&self) -> &str {
        "node"
    }

    fn resolve_version(&self, requested: &str, _target: &Target) -> Result<String, EngineError> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(EngineError::Resolve("empty node version".into()));
        }
        let body = http::fetch_string(INDEX_URL)?;
        let index = parse_index(&body)?;
        resolve(&index, requested)
    }

    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError> {
        let arch = node_arch(&target.arch)?;
        let filename = asset_filename(resolved, &target.os, &arch);
        let url = format!("{DIST_BASE}/v{resolved}/{filename}");
        let shasums_url = format!("{DIST_BASE}/v{resolved}/SHASUMS256.txt");
        let body = http::fetch_string(&shasums_url)?;
        let sha256 = extract_checksum(&body, &filename, ChecksumStyle::Combined, "node")?;
        Ok(Artifact {
            url,
            sha256,
            filename,
        })
    }

    /// node's tarball unpacks to `<slot>/node-v{full}-{os}-{arch}/bin/node`;
    /// the bin dir (node, npm, npx) is its parent. We match the `bin/node`
    /// suffix like the go backend, since `locate_exe` gets only the extracted
    /// set and the slot dir.
    fn locate_exe(
        &self,
        extracted: &[PathBuf],
        slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        let want = Path::new("bin").join("node");
        for p in extracted {
            if p.ends_with(&want) {
                return Ok(p.clone());
            }
        }
        Err(EngineError::Locate(format!(
            "node binary not found under {} ({} entries)",
            slot_dir.display(),
            extracted.len()
        )))
    }
}

/// Remap the engine arch token (`amd64`/`arm64`) to node's dist token.
fn node_arch(arch: &str) -> Result<String, EngineError> {
    match arch {
        "amd64" => Ok("x64".to_string()),
        "arm64" => Ok("arm64".to_string()),
        other => Err(EngineError::UnsupportedPlatform(format!(
            "node has no {other} build"
        ))),
    }
}

/// `node-v{full}-{os}-{arch}.tar.gz` (arch already node-remapped).
fn asset_filename(version: &str, os: &str, arch: &str) -> String {
    format!("node-v{version}-{os}-{arch}.tar.gz")
}

/// One entry of `nodejs.org/dist/index.json`. `lts` is `false` for a
/// non-LTS release or the codename string otherwise; serde's untagged enum
/// captures both shapes.
#[derive(Debug, Clone, Deserialize)]
pub struct Entry {
    pub version: String,
    #[serde(default)]
    pub lts: Lts,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Lts {
    /// `false` → not an LTS line. (The index never emits `true`.)
    Flag(bool),
    /// The LTS codename, e.g. `"Iron"`.
    Codename(String),
}

impl Default for Lts {
    fn default() -> Self {
        Lts::Flag(false)
    }
}

impl Lts {
    fn codename(&self) -> Option<&str> {
        match self {
            Lts::Codename(c) => Some(c),
            Lts::Flag(_) => None,
        }
    }

    fn is_lts(&self) -> bool {
        self.codename().is_some()
    }
}

/// Parse the dist index. Split out so tests feed a fixture offline.
pub fn parse_index(body: &str) -> Result<Vec<Entry>, EngineError> {
    serde_json::from_str(body).map_err(|e| EngineError::Resolve(format!("node index parse: {e}")))
}

/// Resolve a (possibly partial / aliased) pin against the index, which is
/// ordered newest-first. Returns a concrete `x.y.z`.
pub fn resolve(index: &[Entry], requested: &str) -> Result<String, EngineError> {
    if index.is_empty() {
        return Err(EngineError::Resolve("node index is empty".into()));
    }
    let req = requested.trim();
    let lower = req.to_ascii_lowercase();

    // latest / `node` → newest entry.
    if lower == "latest" || lower == "node" {
        return Ok(strip_v(&index[0].version));
    }

    // lts (optionally `lts-<name>` or `lts/<name>`).
    if lower == "lts" {
        return index
            .iter()
            .find(|e| e.lts.is_lts())
            .map(|e| strip_v(&e.version))
            .ok_or_else(|| EngineError::Resolve("node: no LTS release in index".into()));
    }
    if let Some(codename) = lower
        .strip_prefix("lts-")
        .or_else(|| lower.strip_prefix("lts/"))
    {
        return resolve_lts_codename(index, codename);
    }

    // numeric pin: full `x.y.z` validated, partial `x` / `x.y` → highest.
    if is_numeric_pin(req) {
        return resolve_numeric(index, req);
    }

    Err(EngineError::Resolve(format!(
        "node: unrecognised version \"{requested}\" (expected x[.y[.z]], lts, lts-<codename>, or latest)"
    )))
}

fn resolve_lts_codename(index: &[Entry], codename: &str) -> Result<String, EngineError> {
    index
        .iter()
        .find(|e| {
            e.lts
                .codename()
                .is_some_and(|c| c.eq_ignore_ascii_case(codename))
        })
        .map(|e| strip_v(&e.version))
        .ok_or_else(|| {
            EngineError::Resolve(format!("node: no LTS line named \"{codename}\" in index"))
        })
}

/// Highest index entry whose `x.y.z` shares the dotted prefix. A full pin
/// is the degenerate case: it must match exactly one entry, else error so a
/// typo isn't mistaken for a network problem.
fn resolve_numeric(index: &[Entry], requested: &str) -> Result<String, EngineError> {
    let mut matches: Vec<(u64, u64, u64)> = index
        .iter()
        .map(|e| strip_v(&e.version))
        .filter(|v| version_has_prefix(v, requested))
        .filter_map(|v| parse_triple(&v))
        .collect();
    matches.sort_unstable();
    match matches.last() {
        Some((a, b, c)) => Ok(format!("{a}.{b}.{c}")),
        None => Err(EngineError::Resolve(format!(
            "node: no release matches \"{requested}\" in index"
        ))),
    }
}

/// True if every component of `requested` is numeric (e.g. `24`, `24.5`,
/// `24.16.0`). Distinguishes pins from aliases like `lts`/`latest`.
fn is_numeric_pin(requested: &str) -> bool {
    let parts: Vec<&str> = requested.split('.').collect();
    parts.len() <= 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Drop a leading `v` from a dist version string (`v24.16.0` → `24.16.0`).
fn strip_v(version: &str) -> String {
    version.strip_prefix('v').unwrap_or(version).to_string()
}

/// `1` matches `1.2.3`; `1.2` matches `1.2.3` but not `1.20.0`. Component
/// boundaries, mirroring the toml backend's prefix rule.
fn version_has_prefix(version: &str, prefix: &str) -> bool {
    let vp: Vec<&str> = version.split('.').collect();
    let pp: Vec<&str> = prefix.split('.').collect();
    if pp.len() > vp.len() {
        return false;
    }
    vp.iter().zip(pp.iter()).all(|(v, p)| v == p)
}

fn parse_triple(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    Some((a, b, c))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/node_index.json");

    fn index() -> Vec<Entry> {
        parse_index(FIXTURE).unwrap()
    }

    #[test]
    fn arch_remap() {
        assert_eq!(node_arch("amd64").unwrap(), "x64");
        assert_eq!(node_arch("arm64").unwrap(), "arm64");
        assert!(node_arch("riscv64").is_err());
    }

    #[test]
    fn asset_filename_composition() {
        assert_eq!(
            asset_filename("24.16.0", "linux", "x64"),
            "node-v24.16.0-linux-x64.tar.gz"
        );
        assert_eq!(
            asset_filename("22.11.0", "darwin", "arm64"),
            "node-v22.11.0-darwin-arm64.tar.gz"
        );
    }

    #[test]
    fn resolves_full_pin() {
        assert_eq!(resolve(&index(), "22.11.0").unwrap(), "22.11.0");
    }

    #[test]
    fn resolves_partial_major_to_highest_patch() {
        // Fixture has 24.16.0 and 24.5.0; `24` → the highest.
        assert_eq!(resolve(&index(), "24").unwrap(), "24.16.0");
    }

    #[test]
    fn resolves_partial_minor_to_highest_patch() {
        // Fixture has 24.5.0 and 24.5.1; `24.5` → 24.5.1, not 24.16.0.
        assert_eq!(resolve(&index(), "24.5").unwrap(), "24.5.1");
    }

    #[test]
    fn resolves_lts_to_latest_lts() {
        // Newest LTS in the fixture is 22.11.0 (Jod); 24.x is non-LTS.
        assert_eq!(resolve(&index(), "lts").unwrap(), "22.11.0");
    }

    #[test]
    fn resolves_lts_codename_dash_and_slash_case_insensitive() {
        assert_eq!(resolve(&index(), "lts-iron").unwrap(), "20.18.0");
        assert_eq!(resolve(&index(), "lts/Iron").unwrap(), "20.18.0");
        assert_eq!(resolve(&index(), "LTS-IRON").unwrap(), "20.18.0");
    }

    #[test]
    fn resolves_latest_and_node_to_newest() {
        assert_eq!(resolve(&index(), "latest").unwrap(), "24.16.0");
        assert_eq!(resolve(&index(), "node").unwrap(), "24.16.0");
    }

    #[test]
    fn unknown_pin_errors_clearly() {
        let err = resolve(&index(), "99.0.0").unwrap_err();
        assert!(err.to_string().contains("99.0.0"), "msg: {err}");
        assert!(matches!(err, EngineError::Resolve(_)));
    }

    #[test]
    fn unknown_codename_errors() {
        let err = resolve(&index(), "lts-nope").unwrap_err();
        assert!(err.to_string().contains("nope"), "msg: {err}");
    }

    #[test]
    fn garbage_pin_errors() {
        assert!(resolve(&index(), "stable").is_err());
        assert!(resolve(&index(), "24.x").is_err());
    }

    #[test]
    fn lts_flag_false_is_not_lts() {
        let entries = index();
        let non_lts = entries.iter().find(|e| e.version == "v24.16.0").unwrap();
        assert!(!non_lts.lts.is_lts());
        let lts = entries.iter().find(|e| e.version == "v20.18.0").unwrap();
        assert_eq!(lts.lts.codename(), Some("Iron"));
    }

    #[test]
    fn shasums_picks_correct_line() {
        // Per-release SHASUMS256.txt is combined `<hex>  <filename>`.
        let body = "\
aaaa  node-v24.16.0-linux-x64.tar.gz
bbbb  node-v24.16.0-linux-x64.tar.xz
cccc  node-v24.16.0-darwin-arm64.tar.gz
";
        let sha = extract_checksum(
            body,
            "node-v24.16.0-linux-x64.tar.gz",
            ChecksumStyle::Combined,
            "node",
        )
        .unwrap();
        assert_eq!(sha, "aaaa");
    }
}

//! The `zig` runtime backend. zig publishes a machine-readable index at
//! `ziglang.org/download/index.json` that carries, per version and per
//! target, the tarball URL and its sha256 — so both resolution and the
//! artifact come from a single authoritative source (like `node`/`rust`).
//! Bespoke Rust rather than a TOML recipe because the index is keyed by
//! version → target → {tarball, shasum} and the asset is `.tar.xz`.
//!
//! ## Version index
//!
//! `GET https://ziglang.org/download/index.json` returns an object whose
//! top-level keys are version strings (`"0.16.0"`, `"0.13.0"`, …) plus a
//! `"master"` dev channel. Each version maps to an object with some scalar
//! metadata (`version`, `date`, `docs`, …) and one entry per target triple
//! (`"x86_64-linux"`, `"aarch64-macos"`, …):
//! ```json
//! "0.16.0": {
//!   "date": "...",
//!   "x86_64-linux": {
//!     "tarball": "https://ziglang.org/download/0.16.0/zig-x86_64-linux-0.16.0.tar.xz",
//!     "shasum":  "70e4...3d00",
//!     "size":    "55478392"
//!   }
//! }
//! ```
//!
//! ## Resolution
//!
//! - full `0.13.0`        → validated against the index keys.
//! - partial `0` / `0.13` → highest `0.x.y` / `0.13.y` in the index.
//! - `latest` / `zig`     → highest concrete (non-`master`) version.
//! - `master`             → the `master` dev key as-is.
//!
//! ## Asset
//!
//! The `tarball` URL and `shasum` are read straight from the index entry —
//! no URL is composed by hand, so an upstream naming change (the historical
//! `zig-{triple}-{version}` vs `zig-{version}-{triple}` flip) needs no code
//! change here. The archive is `.tar.xz` (see `engine::extract`); it unpacks
//! to a single top-level dir with `zig` at its root, located by basename.
//!
//! ## Target triple
//!
//! engine os/arch → zig index key:
//! - linux/amd64  → x86_64-linux
//! - linux/arm64  → aarch64-linux
//! - darwin/amd64 → x86_64-macos
//! - darwin/arm64 → aarch64-macos

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::backends::Backend;
use crate::engine::{http, Artifact, EngineError, Target};

const INDEX_URL: &str = "https://ziglang.org/download/index.json";

pub struct Zig;

impl Backend for Zig {
    fn name(&self) -> &str {
        "zig"
    }

    fn resolve_version(&self, requested: &str, _target: &Target) -> Result<String, EngineError> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(EngineError::Resolve("empty zig version".into()));
        }
        let body = http::fetch_string(INDEX_URL)?;
        let index = parse_index(&body)?;
        resolve(&index, requested)
    }

    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError> {
        let body = http::fetch_string(INDEX_URL)?;
        let index = parse_index(&body)?;
        let key = zig_target(&target.os, &target.arch)?;
        let release = index
            .get(resolved)
            .ok_or_else(|| EngineError::Resolve(format!("zig: version {resolved} not in index")))?;
        let asset = release.targets.get(&key).ok_or_else(|| {
            EngineError::UnsupportedPlatform(format!("zig {resolved} has no {key} build"))
        })?;
        let filename = filename_from_url(&asset.tarball).ok_or_else(|| {
            EngineError::Resolve(format!(
                "zig index tarball has no filename: {}",
                asset.tarball
            ))
        })?;
        Ok(Artifact {
            url: asset.tarball.clone(),
            sha256: asset.shasum.clone(),
            filename,
        })
    }

    /// zig's tarball unpacks to `<slot>/zig-.../zig`; the exact dir name
    /// varies by version/naming era, so match the `zig` basename. The
    /// archive also ships `lib/std/zig/` (a directory, not the binary),
    /// so the match must reject non-files or it can pick that up instead.
    fn locate_exe(
        &self,
        extracted: &[PathBuf],
        slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        for p in extracted {
            if p.file_name().is_some_and(|n| n == "zig") && p.is_file() {
                return Ok(p.clone());
            }
        }
        Err(EngineError::Locate(format!(
            "zig binary not found under {} ({} entries)",
            slot_dir.display(),
            extracted.len()
        )))
    }
}

/// Remap engine os/arch to a zig index target key.
fn zig_target(os: &str, arch: &str) -> Result<String, EngineError> {
    let key = match (os, arch) {
        ("linux", "amd64") => "x86_64-linux",
        ("linux", "arm64") => "aarch64-linux",
        ("darwin", "amd64") => "x86_64-macos",
        ("darwin", "arm64") => "aarch64-macos",
        _ => {
            return Err(EngineError::UnsupportedPlatform(format!(
                "zig has no {os}/{arch} build"
            )))
        }
    };
    Ok(key.to_string())
}

/// Last path segment of a url (the archive filename).
fn filename_from_url(url: &str) -> Option<String> {
    url.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// One per-target asset entry. zig's `size` is a JSON string; we ignore it.
#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub tarball: String,
    pub shasum: String,
}

/// A release object: scalar metadata (captured loosely) plus the per-target
/// asset map. serde can't split known scalar fields from arbitrary target
/// keys in one struct, so we deserialize every value as either an asset or a
/// scalar via an untagged enum, then keep only the asset-shaped ones.
#[derive(Debug, Clone)]
pub struct Release {
    pub targets: HashMap<String, Asset>,
}

/// A field of a zig release: either a per-target asset object or a scalar
/// metadata value (`date`, `version`, `docs`, `notes`, …). Asset is tried
/// first; anything else (string/number) falls into `Meta`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Field {
    Asset(Asset),
    /// Any non-asset scalar (`date`, `version`, `docs`, …). Consumed and
    /// discarded — `IgnoredAny` reads the value without allocating it.
    Meta(serde::de::IgnoredAny),
}

/// Parse the zig download index into version → release. Split out so tests
/// feed a fixture offline.
pub fn parse_index(body: &str) -> Result<HashMap<String, Release>, EngineError> {
    let raw: HashMap<String, HashMap<String, Field>> = serde_json::from_str(body)
        .map_err(|e| EngineError::Resolve(format!("zig index parse: {e}")))?;
    let mut out = HashMap::new();
    for (version, fields) in raw {
        let mut targets = HashMap::new();
        for (key, field) in fields {
            if let Field::Asset(a) = field {
                targets.insert(key, a);
            }
        }
        out.insert(version, Release { targets });
    }
    Ok(out)
}

/// Resolve a (possibly partial / aliased) pin against the index keys.
pub fn resolve(index: &HashMap<String, Release>, requested: &str) -> Result<String, EngineError> {
    if index.is_empty() {
        return Err(EngineError::Resolve("zig index is empty".into()));
    }
    let req = requested.trim();
    let lower = req.to_ascii_lowercase();

    if lower == "master" {
        return index
            .keys()
            .find(|k| k.as_str() == "master")
            .cloned()
            .ok_or_else(|| EngineError::Resolve("zig: no master channel in index".into()));
    }

    // Concrete x.y.z keys, ignoring `master` and any non-triple key.
    let mut concrete: Vec<(u64, u64, u64)> = index
        .keys()
        .filter_map(|k| parse_triple(k))
        .collect::<Vec<_>>();
    concrete.sort_unstable();

    if lower == "latest" || lower == "zig" {
        return concrete
            .last()
            .map(|(a, b, c)| format!("{a}.{b}.{c}"))
            .ok_or_else(|| EngineError::Resolve("zig: no stable release in index".into()));
    }

    if !is_numeric_pin(req) {
        return Err(EngineError::Resolve(format!(
            "zig: unrecognised version \"{requested}\" (expected x[.y[.z]], latest, zig, or master)"
        )));
    }

    let prefix: Vec<u64> = req.split('.').filter_map(|p| p.parse().ok()).collect();
    let best = concrete
        .iter()
        .filter(|v| version_has_prefix(v, &prefix))
        .max();
    match best {
        Some((a, b, c)) => Ok(format!("{a}.{b}.{c}")),
        None => Err(EngineError::Resolve(format!(
            "zig: no release matches \"{requested}\""
        ))),
    }
}

fn parse_triple(v: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let a = parts[0].parse().ok()?;
    let b = parts[1].parse().ok()?;
    let c = parts[2].parse().ok()?;
    Some((a, b, c))
}

fn is_numeric_pin(requested: &str) -> bool {
    let parts: Vec<&str> = requested.split('.').collect();
    parts.len() <= 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn version_has_prefix(v: &(u64, u64, u64), prefix: &[u64]) -> bool {
    let comps = [v.0, v.1, v.2];
    prefix
        .iter()
        .enumerate()
        .all(|(i, p)| comps.get(i) == Some(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/zig_index.json");

    fn index() -> HashMap<String, Release> {
        parse_index(FIXTURE).unwrap()
    }

    #[test]
    fn target_remap_all() {
        assert_eq!(zig_target("linux", "amd64").unwrap(), "x86_64-linux");
        assert_eq!(zig_target("linux", "arm64").unwrap(), "aarch64-linux");
        assert_eq!(zig_target("darwin", "amd64").unwrap(), "x86_64-macos");
        assert_eq!(zig_target("darwin", "arm64").unwrap(), "aarch64-macos");
        assert!(zig_target("windows", "amd64").is_err());
    }

    #[test]
    fn parses_index_keeping_only_asset_fields() {
        let idx = index();
        let r = idx.get("0.13.0").unwrap();
        // `date`/`version` scalars are dropped; only target assets remain.
        assert!(r.targets.contains_key("x86_64-linux"));
        assert!(r.targets.contains_key("aarch64-macos"));
        assert!(!r.targets.contains_key("date"));
    }

    #[test]
    fn artifact_fields_read_from_index() {
        let idx = index();
        let r = idx.get("0.13.0").unwrap();
        let a = r.targets.get("x86_64-linux").unwrap();
        assert_eq!(
            a.tarball,
            "https://ziglang.org/download/0.13.0/zig-x86_64-linux-0.13.0.tar.xz"
        );
        assert_eq!(
            a.shasum,
            "1111111111111111111111111111111111111111111111111111111111111111"
        );
        assert_eq!(
            filename_from_url(&a.tarball).unwrap(),
            "zig-x86_64-linux-0.13.0.tar.xz"
        );
    }

    #[test]
    fn darwin_arm64_asset_from_index() {
        let idx = index();
        let a = idx
            .get("0.13.0")
            .unwrap()
            .targets
            .get("aarch64-macos")
            .unwrap();
        assert_eq!(
            a.tarball,
            "https://ziglang.org/download/0.13.0/zig-aarch64-macos-0.13.0.tar.xz"
        );
    }

    #[test]
    fn resolves_full_pin() {
        assert_eq!(resolve(&index(), "0.13.0").unwrap(), "0.13.0");
    }

    #[test]
    fn resolves_partial_major_to_highest() {
        // Fixture: 0.13.0 and 0.12.1 → `0` picks the highest.
        assert_eq!(resolve(&index(), "0").unwrap(), "0.13.0");
    }

    #[test]
    fn resolves_partial_minor_to_highest_patch() {
        // Fixture: 0.12.0 and 0.12.1 → `0.12` picks 0.12.1.
        assert_eq!(resolve(&index(), "0.12").unwrap(), "0.12.1");
    }

    #[test]
    fn resolves_latest_and_zig_alias() {
        assert_eq!(resolve(&index(), "latest").unwrap(), "0.13.0");
        assert_eq!(resolve(&index(), "zig").unwrap(), "0.13.0");
    }

    #[test]
    fn resolves_master_channel() {
        assert_eq!(resolve(&index(), "master").unwrap(), "master");
        assert_eq!(resolve(&index(), "MASTER").unwrap(), "master");
    }

    #[test]
    fn unknown_and_garbage_pins_error() {
        assert!(resolve(&index(), "9.9.9").is_err());
        assert!(resolve(&index(), "stable").is_err());
        assert!(resolve(&index(), "0.x").is_err());
    }

    #[test]
    fn locate_exe_skips_lib_std_zig_directory() {
        // 0.16.0 ships lib/std/zig/ (a directory) alongside the real
        // zig-x86_64-linux-0.16.0/zig binary; a directory named "zig" must
        // never be picked over the actual executable.
        let tmp = tempfile::tempdir().unwrap();
        let slot = tmp.path();

        let dir_named_zig = slot.join("zig-x86_64-linux-0.16.0/lib/std/zig");
        std::fs::create_dir_all(&dir_named_zig).unwrap();

        let real_bin = slot.join("zig-x86_64-linux-0.16.0/zig");
        std::fs::write(&real_bin, b"binary-bytes").unwrap();

        let extracted = vec![dir_named_zig, real_bin.clone()];
        let target = Target {
            os: "linux".into(),
            arch: "amd64".into(),
        };
        let found = Zig.locate_exe(&extracted, slot, "0.16.0", &target).unwrap();
        assert_eq!(found, real_bin);
    }
}

//! The `python` runtime backend. CPython is not compiled here — we use the
//! prebuilt, portable `install_only` builds from astral-sh's
//! python-build-standalone, in the same bespoke lane as `node`/`go`
//! (§3.2 of the design).
//!
//! ## Release model & version index
//!
//! python-build-standalone ships one GitHub release per build date (the
//! release *tag* is a date, e.g. `20260510`). Each release bundles the
//! latest patch of every supported CPython minor (3.10 … 3.14) for every
//! target triple, plus a single combined `SHA256SUMS` asset.
//!
//! astral publishes a small pointer file, `latest-release.json`, on the
//! `latest-release` branch:
//! ```json
//! { "version":1, "tag":"20260510",
//!   "asset_url_prefix":"https://github.com/astral-sh/python-build-standalone/releases/download/20260510" }
//! ```
//! skt reads that pointer, then reads the release's `SHA256SUMS` to learn
//! which `(pyver, triple)` `install_only` assets exist and their digests in
//! one fetch. The cache key is the resolved `x.y.z`.
//!
//! ## Resolution
//!
//! - full `3.12.7`  → must be the patch present in the current release.
//! - partial `3.12` → the highest `3.12.z` in the current release.
//!
//! A pin to an older patch that has rolled off the latest release is a hard
//! error naming the available patch — v1 tracks the current release only
//! (documented limitation; matches how the runner image freezes a build).
//!
//! ## Asset
//!
//! `cpython-{pyver}+{tag}-{triple}-install_only.tar.gz`. The archive unpacks
//! to a top-level `python/` with the interpreter at `python/bin/python3`.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::backends::Backend;
use crate::engine::{http, Artifact, EngineError, Target};

const LATEST_RELEASE_URL: &str =
    "https://raw.githubusercontent.com/astral-sh/python-build-standalone/latest-release/latest-release.json";

pub struct Python;

impl Backend for Python {
    fn name(&self) -> &str {
        "python"
    }

    fn resolve_version(&self, requested: &str, target: &Target) -> Result<String, EngineError> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(EngineError::Resolve("empty python version".into()));
        }
        let triple = python_triple(&target.os, &target.arch)?;
        let release = fetch_latest_release()?;
        let sums = http::fetch_string(&format!("{}/SHA256SUMS", release.asset_url_prefix))?;
        let catalog = parse_install_only(&sums, &triple);
        resolve(&catalog, requested)
    }

    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError> {
        let triple = python_triple(&target.os, &target.arch)?;
        let release = fetch_latest_release()?;
        let sums = http::fetch_string(&format!("{}/SHA256SUMS", release.asset_url_prefix))?;
        let filename = asset_filename(resolved, &release.tag, &triple);
        let sha256 = find_sha(&sums, &filename)?;
        let url = format!("{}/{}", release.asset_url_prefix, filename);
        Ok(Artifact {
            url,
            sha256,
            filename,
        })
    }

    /// The `install_only` archive unpacks to `<slot>/python/bin/python3`.
    fn locate_exe(
        &self,
        extracted: &[PathBuf],
        slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        let want = Path::new("python").join("bin").join("python3");
        for p in extracted {
            if p.ends_with(&want) {
                return Ok(p.clone());
            }
        }
        Err(EngineError::Locate(format!(
            "python binary not found under {} ({} entries)",
            slot_dir.display(),
            extracted.len()
        )))
    }
}

/// The `latest-release.json` pointer file.
#[derive(Debug, Clone, Deserialize)]
pub struct LatestRelease {
    pub tag: String,
    pub asset_url_prefix: String,
}

fn fetch_latest_release() -> Result<LatestRelease, EngineError> {
    let body = http::fetch_string(LATEST_RELEASE_URL)?;
    parse_latest_release(&body)
}

pub fn parse_latest_release(body: &str) -> Result<LatestRelease, EngineError> {
    serde_json::from_str(body)
        .map_err(|e| EngineError::Resolve(format!("python latest-release.json parse: {e}")))
}

/// Remap the engine os/arch tokens to a python-build-standalone triple.
/// Linux uses `-gnu` (the portable glibc build).
fn python_triple(os: &str, arch: &str) -> Result<String, EngineError> {
    let triple = match (os, arch) {
        ("linux", "amd64") => "x86_64-unknown-linux-gnu",
        ("linux", "arm64") => "aarch64-unknown-linux-gnu",
        ("darwin", "amd64") => "x86_64-apple-darwin",
        ("darwin", "arm64") => "aarch64-apple-darwin",
        _ => {
            return Err(EngineError::UnsupportedPlatform(format!(
                "python-build-standalone has no {os}/{arch} install_only build"
            )))
        }
    };
    Ok(triple.to_string())
}

/// `cpython-{pyver}+{tag}-{triple}-install_only.tar.gz`.
fn asset_filename(pyver: &str, tag: &str, triple: &str) -> String {
    format!("cpython-{pyver}+{tag}-{triple}-install_only.tar.gz")
}

/// Pull the `x.y.z` versions of every `install_only` asset for `triple` out
/// of a `SHA256SUMS` body. The plain `install_only` variant only (not
/// `install_only_stripped`). Split out for offline fixture tests.
pub fn parse_install_only(sums: &str, triple: &str) -> Vec<String> {
    let mut versions = Vec::new();
    let suffix = format!("-{triple}-install_only.tar.gz");
    for line in sums.lines() {
        // `<hex>  <filename>`
        let name = match line.split_whitespace().nth(1) {
            Some(n) => n,
            None => continue,
        };
        let name = name.trim_start_matches('*');
        if let Some(ver) = parse_install_only_version(name, &suffix) {
            versions.push(ver);
        }
    }
    versions
}

/// Extract `x.y.z` from `cpython-{x.y.z}+{tag}{suffix}` where `suffix` is the
/// triple + `-install_only.tar.gz`. Returns `None` for any other shape
/// (e.g. `install_only_stripped`, or another triple).
fn parse_install_only_version(name: &str, suffix: &str) -> Option<String> {
    let rest = name.strip_prefix("cpython-")?;
    let rest = rest.strip_suffix(suffix)?;
    // rest is now `x.y.z+tag`; take the version before `+`.
    let ver = rest.split('+').next()?;
    if is_triple(ver) {
        Some(ver.to_string())
    } else {
        None
    }
}

/// True for a numeric `x.y.z`.
fn is_triple(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Resolve a (partial or full) pin against the catalog of available
/// `x.y.z` versions, picking the highest match on component boundaries.
pub fn resolve(catalog: &[String], requested: &str) -> Result<String, EngineError> {
    let req = requested.trim();
    if !is_numeric_pin(req) {
        return Err(EngineError::Resolve(format!(
            "python: unrecognised version \"{requested}\" (expected x[.y[.z]])"
        )));
    }
    let mut matches: Vec<(u64, u64, u64)> = catalog
        .iter()
        .filter(|v| version_has_prefix(v, req))
        .filter_map(|v| parse_triple(v))
        .collect();
    matches.sort_unstable();
    match matches.last() {
        Some((a, b, c)) => Ok(format!("{a}.{b}.{c}")),
        None => Err(EngineError::Resolve(format!(
            "python: no install_only build for \"{requested}\" in the current release"
        ))),
    }
}

/// Pick the sha256 for `filename` from a combined `SHA256SUMS` body.
fn find_sha(sums: &str, filename: &str) -> Result<String, EngineError> {
    for line in sums.lines() {
        let mut fields = line.split_whitespace();
        let hex = match fields.next() {
            Some(h) => h,
            None => continue,
        };
        if let Some(name) = fields.next() {
            if name.trim_start_matches('*') == filename {
                return Ok(hex.to_string());
            }
        }
    }
    Err(EngineError::Resolve(format!(
        "python: checksum for {filename} not in SHA256SUMS"
    )))
}

fn is_numeric_pin(requested: &str) -> bool {
    let parts: Vec<&str> = requested.split('.').collect();
    parts.len() <= 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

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

    const SUMS: &str = include_str!("../../tests/fixtures/python_sha256sums.txt");

    #[test]
    fn triple_remap() {
        assert_eq!(
            python_triple("linux", "amd64").unwrap(),
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            python_triple("linux", "arm64").unwrap(),
            "aarch64-unknown-linux-gnu"
        );
        assert_eq!(
            python_triple("darwin", "arm64").unwrap(),
            "aarch64-apple-darwin"
        );
        assert_eq!(
            python_triple("darwin", "amd64").unwrap(),
            "x86_64-apple-darwin"
        );
        assert!(python_triple("windows", "amd64").is_err());
    }

    #[test]
    fn asset_filename_composition() {
        assert_eq!(
            asset_filename("3.12.13", "20260510", "x86_64-unknown-linux-gnu"),
            "cpython-3.12.13+20260510-x86_64-unknown-linux-gnu-install_only.tar.gz"
        );
    }

    #[test]
    fn parses_latest_release_pointer() {
        let body = r#"{"version":1,"tag":"20260510","release_url":"x","asset_url_prefix":"https://example/download/20260510"}"#;
        let r = parse_latest_release(body).unwrap();
        assert_eq!(r.tag, "20260510");
        assert_eq!(r.asset_url_prefix, "https://example/download/20260510");
    }

    #[test]
    fn catalog_filters_to_triple_and_install_only() {
        let catalog = parse_install_only(SUMS, "x86_64-unknown-linux-gnu");
        // Both 3.12 patches present; the stripped variant + other triples
        // must be excluded.
        assert!(catalog.contains(&"3.12.13".to_string()));
        assert!(catalog.contains(&"3.12.7".to_string()));
        assert!(catalog.contains(&"3.11.15".to_string()));
        // darwin asset must not leak into the linux catalog.
        assert!(!catalog.contains(&"3.99.0".to_string()));
    }

    #[test]
    fn resolves_partial_minor_to_highest_patch() {
        let catalog = parse_install_only(SUMS, "x86_64-unknown-linux-gnu");
        assert_eq!(resolve(&catalog, "3.12").unwrap(), "3.12.13");
    }

    #[test]
    fn resolves_full_pin_present_in_release() {
        let catalog = parse_install_only(SUMS, "x86_64-unknown-linux-gnu");
        assert_eq!(resolve(&catalog, "3.12.7").unwrap(), "3.12.7");
    }

    #[test]
    fn resolves_bare_major_minor_family() {
        let catalog = parse_install_only(SUMS, "x86_64-unknown-linux-gnu");
        // `3` → highest 3.x.y across the catalog (3.14.5 in the fixture).
        assert_eq!(resolve(&catalog, "3").unwrap(), "3.14.5");
    }

    #[test]
    fn missing_version_errors_clearly() {
        let catalog = parse_install_only(SUMS, "x86_64-unknown-linux-gnu");
        let err = resolve(&catalog, "3.9").unwrap_err();
        assert!(err.to_string().contains("3.9"), "msg: {err}");
        assert!(matches!(err, EngineError::Resolve(_)));
    }

    #[test]
    fn garbage_pin_errors() {
        let catalog = parse_install_only(SUMS, "x86_64-unknown-linux-gnu");
        assert!(resolve(&catalog, "stable").is_err());
        assert!(resolve(&catalog, "3.x").is_err());
    }

    #[test]
    fn find_sha_picks_correct_line() {
        let sha = find_sha(
            SUMS,
            "cpython-3.12.13+20260510-x86_64-unknown-linux-gnu-install_only.tar.gz",
        )
        .unwrap();
        assert_eq!(
            sha,
            "e7332b4b4bb85006deb48d251c786a04c14de104c9b3a006b33457a4a604b8bc"
        );
    }

    #[test]
    fn find_sha_missing_errors() {
        assert!(find_sha(SUMS, "cpython-9.9.9+nope-install_only.tar.gz").is_err());
    }

    // Real resolve+download from astral's releases. Run with:
    // cargo test -- --ignored
    #[test]
    #[ignore]
    fn install_python_partial_pin_over_network() {
        let target = Target::host().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let report = backends::install("python", "3.12", &target, tmp.path()).unwrap();
        assert!(
            report.resolved.starts_with("3.12."),
            "resolved={}",
            report.resolved
        );
        assert!(report.bin.ends_with("python/bin/python3"));
        assert!(std::path::Path::new(&report.bin).exists());
        assert!(!report.cached);

        let again = backends::install("python", "3.12", &target, tmp.path()).unwrap();
        assert!(again.cached);
    }

    use crate::backends;
}

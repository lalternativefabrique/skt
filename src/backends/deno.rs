//! The `deno` runtime backend. deno ships per-release GitHub assets — a
//! single-binary zip per platform plus a sibling `.sha256sum` — so version
//! resolution rides on git tags (like the declarative backend's partial
//! path) while the asset/checksum URLs are composed directly. Bespoke Rust
//! rather than a TOML recipe because the asset name uses a full Rust target
//! triple, not the engine's `{os}-{arch}` tokens.
//!
//! ## Version index
//!
//! deno has no machine-readable version manifest; releases are git tags on
//! `github.com/denoland/deno` of the form `v<x.y.z>`. We list tags via
//! `git ls-remote` and keep the ones matching `^v?(\d+\.\d+\.\d+)$`
//! (stable only — `-rc`/`-beta` tags are dropped).
//!
//! ## Resolution
//!
//! - full `2.8.1`        → validated against the tag list.
//! - partial `2` / `2.8` → highest `2.x.y` / `2.8.y` among the tags.
//! - `latest` / `deno`   → the highest stable tag.
//!
//! ## Asset
//!
//! `https://github.com/denoland/deno/releases/download/v{version}/
//! deno-{triple}.zip`, verified against the sibling
//! `deno-{triple}.zip.sha256sum` (GNU `sha256sum` line: `<hex>  <file>`,
//! so `ChecksumStyle::Single` picks the leading hex). The zip contains a
//! single flat `deno` executable at the root.
//!
//! ## Target triple
//!
//! engine os/arch → Rust triple:
//! - linux/amd64  → x86_64-unknown-linux-gnu
//! - linux/arm64  → aarch64-unknown-linux-gnu
//! - darwin/amd64 → x86_64-apple-darwin
//! - darwin/arm64 → aarch64-apple-darwin

use std::path::{Path, PathBuf};

use crate::backends::toml_backend::{extract_checksum, ChecksumStyle};
use crate::backends::Backend;
use crate::engine::{http, Artifact, EngineError, Target};

const GIT_URL: &str = "https://github.com/denoland/deno.git";
const RELEASE_BASE: &str = "https://github.com/denoland/deno/releases/download";

pub struct Deno;

impl Backend for Deno {
    fn name(&self) -> &str {
        "deno"
    }

    fn resolve_version(&self, requested: &str, _target: &Target) -> Result<String, EngineError> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(EngineError::Resolve("empty deno version".into()));
        }
        let tags = http::list_git_tags(GIT_URL)?;
        let versions = stable_versions(&tags);
        resolve(&versions, requested)
    }

    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError> {
        let triple = deno_triple(&target.os, &target.arch)?;
        let filename = asset_filename(&triple);
        let url = format!("{RELEASE_BASE}/v{resolved}/{filename}");
        let checksum_url = format!("{url}.sha256sum");
        let body = http::fetch_string(&checksum_url)?;
        // The .sha256sum is a GNU `<hex>  <file>` line; Single takes field 1
        // (also tolerates a bare-hex body).
        let sha256 = extract_checksum(&body, &filename, ChecksumStyle::Single, "deno")?;
        Ok(Artifact {
            url,
            sha256,
            filename,
        })
    }

    /// The zip unpacks to a single flat `deno` at the slot root.
    fn locate_exe(
        &self,
        extracted: &[PathBuf],
        slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        for p in extracted {
            if p.file_name().is_some_and(|n| n == "deno") {
                return Ok(p.clone());
            }
        }
        Err(EngineError::Locate(format!(
            "deno binary not found under {} ({} entries)",
            slot_dir.display(),
            extracted.len()
        )))
    }
}

/// Remap engine os/arch to deno's Rust target triple.
fn deno_triple(os: &str, arch: &str) -> Result<String, EngineError> {
    let triple = match (os, arch) {
        ("linux", "amd64") => "x86_64-unknown-linux-gnu",
        ("linux", "arm64") => "aarch64-unknown-linux-gnu",
        ("darwin", "amd64") => "x86_64-apple-darwin",
        ("darwin", "arm64") => "aarch64-apple-darwin",
        _ => {
            return Err(EngineError::UnsupportedPlatform(format!(
                "deno has no {os}/{arch} build"
            )))
        }
    };
    Ok(triple.to_string())
}

/// `deno-{triple}.zip`.
fn asset_filename(triple: &str) -> String {
    format!("deno-{triple}.zip")
}

/// Parse a deno tag into a stable `(major, minor, patch)`. Matches
/// `^v?(\d+\.\d+\.\d+)$`; pre-release tags (`-rc`, `-beta`) are rejected.
fn parse_stable_tag(tag: &str) -> Option<(u64, u64, u64)> {
    let v = tag.strip_prefix('v').unwrap_or(tag);
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let a = parts[0].parse().ok()?;
    let b = parts[1].parse().ok()?;
    let c = parts[2].parse().ok()?;
    Some((a, b, c))
}

/// Keep stable `x.y.z` triples from a raw tag list.
fn stable_versions(tags: &[String]) -> Vec<(u64, u64, u64)> {
    tags.iter().filter_map(|t| parse_stable_tag(t)).collect()
}

/// Resolve a (possibly partial / aliased) pin against the parsed versions.
/// Split out so tests run offline.
pub fn resolve(versions: &[(u64, u64, u64)], requested: &str) -> Result<String, EngineError> {
    if versions.is_empty() {
        return Err(EngineError::Resolve(
            "deno: no stable releases found".into(),
        ));
    }
    let req = requested.trim();
    let lower = req.to_ascii_lowercase();

    if lower == "latest" || lower == "deno" {
        let (a, b, c) = versions.iter().max().unwrap();
        return Ok(format!("{a}.{b}.{c}"));
    }

    if !is_numeric_pin(req) {
        return Err(EngineError::Resolve(format!(
            "deno: unrecognised version \"{requested}\" (expected x[.y[.z]], latest, or deno)"
        )));
    }

    let prefix: Vec<u64> = req.split('.').filter_map(|p| p.parse().ok()).collect();
    let best = versions
        .iter()
        .filter(|v| version_has_prefix(v, &prefix))
        .max();
    match best {
        Some((a, b, c)) => Ok(format!("{a}.{b}.{c}")),
        None => Err(EngineError::Resolve(format!(
            "deno: no release matches \"{requested}\""
        ))),
    }
}

/// True if every dotted component of `requested` is numeric (≤3 parts).
fn is_numeric_pin(requested: &str) -> bool {
    let parts: Vec<&str> = requested.split('.').collect();
    parts.len() <= 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// `[2]` matches `2.8.1`; `[2,8]` matches `2.8.1` but not `2.10.0`.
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

    fn versions() -> Vec<(u64, u64, u64)> {
        // Mixed stable + pre-release tags as git ls-remote would return.
        let tags: Vec<String> = [
            "v2.8.1",
            "v2.8.0",
            "v2.7.5",
            "v1.46.3",
            "v2.8.2-rc.1",
            "nightly",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        stable_versions(&tags)
    }

    #[test]
    fn triple_remap_all_targets() {
        assert_eq!(
            deno_triple("linux", "amd64").unwrap(),
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            deno_triple("linux", "arm64").unwrap(),
            "aarch64-unknown-linux-gnu"
        );
        assert_eq!(
            deno_triple("darwin", "amd64").unwrap(),
            "x86_64-apple-darwin"
        );
        assert_eq!(
            deno_triple("darwin", "arm64").unwrap(),
            "aarch64-apple-darwin"
        );
        assert!(deno_triple("windows", "amd64").is_err());
    }

    #[test]
    fn asset_and_url_composition() {
        let triple = deno_triple("linux", "amd64").unwrap();
        let filename = asset_filename(&triple);
        assert_eq!(filename, "deno-x86_64-unknown-linux-gnu.zip");
        let url = format!("{RELEASE_BASE}/v2.8.1/{filename}");
        assert_eq!(
            url,
            "https://github.com/denoland/deno/releases/download/v2.8.1/deno-x86_64-unknown-linux-gnu.zip"
        );
        assert_eq!(
            format!("{url}.sha256sum"),
            "https://github.com/denoland/deno/releases/download/v2.8.1/deno-x86_64-unknown-linux-gnu.zip.sha256sum"
        );
    }

    #[test]
    fn darwin_arm64_asset() {
        let triple = deno_triple("darwin", "arm64").unwrap();
        assert_eq!(asset_filename(&triple), "deno-aarch64-apple-darwin.zip");
    }

    #[test]
    fn stable_tag_parsing_drops_prerelease() {
        assert_eq!(parse_stable_tag("v2.8.1"), Some((2, 8, 1)));
        assert_eq!(parse_stable_tag("2.8.1"), Some((2, 8, 1)));
        assert_eq!(parse_stable_tag("v2.8.2-rc.1"), None);
        assert_eq!(parse_stable_tag("nightly"), None);
        assert_eq!(parse_stable_tag("v2.8"), None);
    }

    #[test]
    fn resolves_full_pin() {
        assert_eq!(resolve(&versions(), "2.8.1").unwrap(), "2.8.1");
    }

    #[test]
    fn resolves_partial_major_to_highest() {
        assert_eq!(resolve(&versions(), "2").unwrap(), "2.8.1");
    }

    #[test]
    fn resolves_partial_minor_to_highest_patch() {
        assert_eq!(resolve(&versions(), "2.8").unwrap(), "2.8.1");
        assert_eq!(resolve(&versions(), "2.7").unwrap(), "2.7.5");
    }

    #[test]
    fn resolves_latest_and_deno_alias() {
        assert_eq!(resolve(&versions(), "latest").unwrap(), "2.8.1");
        assert_eq!(resolve(&versions(), "deno").unwrap(), "2.8.1");
    }

    #[test]
    fn unknown_pin_errors() {
        let err = resolve(&versions(), "9.9.9").unwrap_err();
        assert!(err.to_string().contains("9.9.9"), "msg: {err}");
    }

    #[test]
    fn garbage_pin_errors() {
        assert!(resolve(&versions(), "stable").is_err());
        assert!(resolve(&versions(), "2.x").is_err());
    }

    #[test]
    fn checksum_single_handles_gnu_line() {
        // deno's .sha256sum is `<hex>  <file>`; Single takes the hex.
        let body = "abc123  deno-x86_64-unknown-linux-gnu.zip\n";
        let sha = extract_checksum(
            body,
            "deno-x86_64-unknown-linux-gnu.zip",
            ChecksumStyle::Single,
            "deno",
        )
        .unwrap();
        assert_eq!(sha, "abc123");
    }
}

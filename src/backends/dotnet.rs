//! The `dotnet` SDK backend — SKELETON, intentionally not registered.
//!
//! ## What works
//!
//! Version resolution and asset selection are complete and tested offline:
//!
//! - `releases-index.json` lists channels (`"channel-version": "10.0"`,
//!   each with a `"releases.json"` URL and a `"latest-sdk"`).
//! - A channel's `releases.json` lists `releases[]`, each with an
//!   `sdk.files[]` of `{ name, rid, url, hash }`.
//! - We resolve `10.0` → that channel's `latest-sdk` (e.g. `10.0.300`), a
//!   full `10.0.300` → validated against the release list, and pick the
//!   `linux-x64`/`osx-arm64`/… SDK file for the target.
//!
//! ## Why it is NOT wired into the registry
//!
//! The `hash` field in dotnet's release metadata is a **sha512** digest
//! (128 hex chars). skt's engine (`engine::checksum`) hashes and verifies
//! downloads with **sha256** only. Wiring dotnet now would make every
//! install fail with a checksum mismatch — a broken tool. Lifting the
//! blocker means teaching the engine a per-artifact digest algorithm
//! (sha256/sha512) and threading it through `Artifact` + `checksum::verify`;
//! that touches the shared download path for every backend and is out of
//! scope for this change. Until then `dotnet` stays an unregistered module
//! whose resolution logic is unit-tested so it's ready to flip on.
//!
//! ## Asset layout (for when it is wired)
//!
//! `dotnet-sdk-{version}-{rid}.tar.gz` (gzip, already supported), unpacking
//! to a `dotnet` executable at the archive root. rid map:
//! - linux/amd64  → linux-x64
//! - linux/arm64  → linux-arm64
//! - darwin/amd64 → osx-x64
//! - darwin/arm64 → osx-arm64

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::backends::Backend;
use crate::engine::{Artifact, EngineError, Target};

#[allow(dead_code)]
const RELEASES_INDEX_URL: &str =
    "https://builds.dotnet.microsoft.com/dotnet/release-metadata/releases-index.json";

pub struct Dotnet;

impl Backend for Dotnet {
    fn name(&self) -> &str {
        "dotnet"
    }

    fn resolve_version(&self, _requested: &str, _target: &Target) -> Result<String, EngineError> {
        Err(unsupported())
    }

    fn artifact(&self, _resolved: &str, _target: &Target) -> Result<Artifact, EngineError> {
        Err(unsupported())
    }

    fn locate_exe(
        &self,
        _extracted: &[PathBuf],
        _slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        Err(unsupported())
    }
}

/// The hard, honest error if the backend is ever reached (it isn't
/// registered, but the trait must be total).
fn unsupported() -> EngineError {
    EngineError::UnsupportedPlatform(
        "dotnet backend is not yet wired: engine verifies sha256 but dotnet \
         publishes sha512 checksums (see src/backends/dotnet.rs header)"
            .into(),
    )
}

/// Remap engine os/arch to a dotnet RID. Unused until the backend is wired
/// (see header); exercised by the unit tests so the mapping stays correct.
#[allow(dead_code)]
fn dotnet_rid(os: &str, arch: &str) -> Result<String, EngineError> {
    let rid = match (os, arch) {
        ("linux", "amd64") => "linux-x64",
        ("linux", "arm64") => "linux-arm64",
        ("darwin", "amd64") => "osx-x64",
        ("darwin", "arm64") => "osx-arm64",
        _ => {
            return Err(EngineError::UnsupportedPlatform(format!(
                "dotnet has no {os}/{arch} SDK"
            )))
        }
    };
    Ok(rid.to_string())
}

// ---- releases-index.json ----

#[derive(Debug, Deserialize)]
pub struct ReleasesIndex {
    #[serde(rename = "releases-index")]
    pub channels: Vec<ChannelEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChannelEntry {
    #[serde(rename = "channel-version")]
    pub channel_version: String,
    #[serde(rename = "latest-sdk")]
    pub latest_sdk: String,
    #[serde(rename = "releases.json")]
    pub releases_json: String,
}

impl ReleasesIndex {
    pub fn parse(body: &str) -> Result<Self, EngineError> {
        serde_json::from_str(body)
            .map_err(|e| EngineError::Resolve(format!("dotnet releases-index parse: {e}")))
    }

    /// The channel matching a `major.minor` pin (`10.0`).
    pub fn channel(&self, version: &str) -> Option<&ChannelEntry> {
        self.channels.iter().find(|c| c.channel_version == version)
    }
}

// ---- <channel>/releases.json ----

#[derive(Debug, Deserialize)]
pub struct ChannelReleases {
    #[serde(rename = "latest-sdk")]
    pub latest_sdk: String,
    pub releases: Vec<ReleaseEntry>,
}

#[derive(Debug, Deserialize)]
pub struct ReleaseEntry {
    #[serde(default)]
    pub sdk: Option<Sdk>,
}

#[derive(Debug, Deserialize)]
pub struct Sdk {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub files: Vec<SdkFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SdkFile {
    pub name: String,
    pub rid: String,
    pub url: String,
    /// sha512 hex — the reason this backend can't be wired yet.
    pub hash: String,
}

impl ChannelReleases {
    pub fn parse(body: &str) -> Result<Self, EngineError> {
        serde_json::from_str(body)
            .map_err(|e| EngineError::Resolve(format!("dotnet releases parse: {e}")))
    }

    /// The SDK file (a `.tar.gz` on unix) for a resolved version + rid.
    pub fn sdk_file(&self, version: &str, rid: &str) -> Result<&SdkFile, EngineError> {
        for r in &self.releases {
            let Some(sdk) = &r.sdk else { continue };
            if sdk.version != version {
                continue;
            }
            for f in &sdk.files {
                if f.rid == rid && f.name.ends_with(".tar.gz") {
                    return Ok(f);
                }
            }
        }
        Err(EngineError::Resolve(format!(
            "dotnet: no SDK {version} tar.gz for {rid}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = include_str!("../../tests/fixtures/dotnet_releases_index.json");
    const CHANNEL: &str = include_str!("../../tests/fixtures/dotnet_channel_releases.json");

    #[test]
    fn rid_remap() {
        assert_eq!(dotnet_rid("linux", "amd64").unwrap(), "linux-x64");
        assert_eq!(dotnet_rid("linux", "arm64").unwrap(), "linux-arm64");
        assert_eq!(dotnet_rid("darwin", "amd64").unwrap(), "osx-x64");
        assert_eq!(dotnet_rid("darwin", "arm64").unwrap(), "osx-arm64");
        assert!(dotnet_rid("windows", "amd64").is_err());
    }

    #[test]
    fn index_resolves_channel_to_latest_sdk() {
        let idx = ReleasesIndex::parse(INDEX).unwrap();
        let ch = idx.channel("10.0").unwrap();
        assert_eq!(ch.latest_sdk, "10.0.300");
        assert_eq!(
            ch.releases_json,
            "https://builds.dotnet.microsoft.com/dotnet/release-metadata/10.0/releases.json"
        );
        assert!(idx.channel("99.0").is_none());
    }

    #[test]
    fn channel_picks_sdk_tarball_for_rid() {
        let ch = ChannelReleases::parse(CHANNEL).unwrap();
        assert_eq!(ch.latest_sdk, "10.0.300");
        let f = ch.sdk_file("10.0.300", "linux-x64").unwrap();
        assert_eq!(f.name, "dotnet-sdk-10.0.300-linux-x64.tar.gz");
        assert_eq!(
            f.url,
            "https://builds.dotnet.microsoft.com/dotnet/Sdk/10.0.300/dotnet-sdk-10.0.300-linux-x64.tar.gz"
        );
        // The blocker: this is a 128-char sha512, not a sha256.
        assert_eq!(f.hash.len(), 128);
    }

    #[test]
    fn channel_missing_rid_errors() {
        let ch = ChannelReleases::parse(CHANNEL).unwrap();
        assert!(ch.sdk_file("10.0.300", "linux-riscv64").is_err());
    }

    #[test]
    fn backend_is_unwired_and_errors_loudly() {
        let target = Target {
            os: "linux".into(),
            arch: "amd64".into(),
        };
        assert!(Dotnet.resolve_version("10.0", &target).is_err());
    }
}

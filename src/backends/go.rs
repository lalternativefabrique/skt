//! The `go` runtime backend. Resolves versions and checksums from the
//! go.dev/dl JSON manifest; archives are flat tar.gz with a top-level
//! `go/` dir and the binary at `go/bin/go`. Ported from sklp's
//! `tools/golang.go:goManifestSHA`.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::backends::Backend;
use crate::engine::{http, Artifact, EngineError, Target};

const MANIFEST_URL: &str = "https://go.dev/dl/?mode=json&include=all";

pub struct Go;

impl Backend for Go {
    fn name(&self) -> &str {
        "go"
    }

    /// Step 1 treats the pin as already concrete (e.g. `1.25.5`). Partial
    /// resolution lands in a later step; for now we validate the artifact
    /// exists by reusing the manifest lookup in `artifact`.
    fn resolve_version(&self, requested: &str, _target: &Target) -> Result<String, EngineError> {
        if requested.trim().is_empty() {
            return Err(EngineError::Resolve("empty go version".into()));
        }
        Ok(requested.to_string())
    }

    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError> {
        let body = http::fetch_string(MANIFEST_URL)?;
        let sha256 = manifest_sha(resolved, &target.os, &target.arch, &body)?;
        Ok(Artifact {
            url: archive_url(resolved, &target.os, &target.arch),
            sha256,
            filename: archive_filename(resolved, &target.os, &target.arch),
        })
    }

    /// go's archive unpacks to `<slot>/go/bin/go`.
    fn locate_exe(
        &self,
        extracted: &[PathBuf],
        slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        let want = slot_dir.join("go").join("bin").join("go");
        if extracted.iter().any(|p| p == &want) {
            return Ok(want);
        }
        // Fall back to suffix match in case extraction normalized paths.
        for p in extracted {
            if p.ends_with(Path::new("go/bin/go")) {
                return Ok(p.clone());
            }
        }
        Err(EngineError::Locate(format!(
            "go binary not found under {} ({} entries)",
            slot_dir.display(),
            extracted.len()
        )))
    }
}

/// `https://go.dev/dl/go<version>.<os>-<arch>.tar.gz`.
fn archive_url(version: &str, os: &str, arch: &str) -> String {
    format!("https://go.dev/dl/{}", archive_filename(version, os, arch))
}

fn archive_filename(version: &str, os: &str, arch: &str) -> String {
    format!("go{version}.{os}-{arch}.tar.gz")
}

#[derive(Deserialize)]
struct Release {
    version: String,
    #[serde(default)]
    files: Vec<File>,
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    os: String,
    #[serde(default)]
    arch: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    kind: String,
}

/// Walk the go.dev manifest for the archive sha256 of (version, os, arch).
/// Split out so tests feed a fixture without the network. A missing
/// version yields a clear error so a typo isn't mistaken for a net issue.
pub fn manifest_sha(
    version: &str,
    os: &str,
    arch: &str,
    manifest_body: &str,
) -> Result<String, EngineError> {
    let releases: Vec<Release> = serde_json::from_str(manifest_body)
        .map_err(|e| EngineError::Resolve(format!("go manifest parse: {e}")))?;

    let want = format!("go{version}");
    for r in &releases {
        if r.version != want {
            continue;
        }
        for f in &r.files {
            if f.os == os && f.arch == arch && f.kind == "archive" {
                return Ok(f.sha256.clone());
            }
        }
    }
    Err(EngineError::Resolve(format!(
        "go manifest: no archive for {want} {os}/{arch}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/go_manifest.json");

    #[test]
    fn url_composition() {
        assert_eq!(
            archive_url("1.25.5", "linux", "amd64"),
            "https://go.dev/dl/go1.25.5.linux-amd64.tar.gz"
        );
        assert_eq!(
            archive_url("1.25.5", "darwin", "arm64"),
            "https://go.dev/dl/go1.25.5.darwin-arm64.tar.gz"
        );
    }

    #[test]
    fn manifest_finds_archive_sha() {
        let sha = manifest_sha("1.25.5", "linux", "amd64", FIXTURE).unwrap();
        assert_eq!(
            sha,
            "1111111111111111111111111111111111111111111111111111111111111111"
        );
        let sha = manifest_sha("1.25.5", "darwin", "arm64", FIXTURE).unwrap();
        assert_eq!(
            sha,
            "2222222222222222222222222222222222222222222222222222222222222222"
        );
    }

    #[test]
    fn manifest_ignores_non_archive_kinds() {
        // linux/amd64 also has an "installer" kind in the fixture; we must
        // return the archive sha, not the installer one.
        let sha = manifest_sha("1.25.5", "linux", "amd64", FIXTURE).unwrap();
        assert_ne!(
            sha,
            "9999999999999999999999999999999999999999999999999999999999999999"
        );
    }

    #[test]
    fn missing_version_errors_clearly() {
        let err = manifest_sha("9.9.9", "linux", "amd64", FIXTURE).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("go9.9.9"), "unexpected message: {msg}");
        assert!(matches!(err, EngineError::Resolve(_)));
    }

    #[test]
    fn missing_arch_errors() {
        assert!(manifest_sha("1.25.5", "linux", "riscv64", FIXTURE).is_err());
    }
}

//! The `php` backend — SKELETON, intentionally not registered.
//!
//! ## Why there is no clean hermetic install
//!
//! php.net ships **source** tarballs (`php-8.4.1.tar.gz`/`.tar.xz`) only;
//! there is no official prebuilt, per-(os,arch), checksummed binary the
//! engine can download → verify → extract → run:
//!
//! - Building from source needs a C toolchain plus a long list of `-dev`
//!   headers (libxml2, sqlite, openssl, …) and a `./configure && make` — not
//!   a download-and-run artifact, and not hermetic.
//! - Prebuilt static binaries exist via the third-party `static-php-cli`
//!   project (`crazywhalecc/static-php-cli`, which publishes
//!   `php-<ver>-<flavor>-<os>-<arch>` assets on GitHub releases with
//!   checksums). That is the most promising future source, but the asset
//!   matrix (which extensions, which `cli`/`fpm` flavor) is a product
//!   decision, and it is a third party rather than php.net.
//!
//! Per the "ship nothing broken" rule this backend is a documented skeleton
//! and is **not** registered in `native_backend`, so `skt install php`
//! returns "unknown tool" instead of a half-working installer.
//!
//! ## What lifting the blocker would take
//!
//! Adopt `static-php-cli` (or another official source if one appears) as a
//! GitHub-release backend in the same shape as `deno`: resolve via tags,
//! compose `php-{version}-cli-{os}-{arch}` assets, verify the published
//! checksum. The os/arch token map and flavor selection are the open design
//! points; that is a larger decision than this change.

use std::path::{Path, PathBuf};

use crate::backends::Backend;
use crate::engine::{Artifact, EngineError, Target};

pub struct Php;

impl Backend for Php {
    fn name(&self) -> &str {
        "php"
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

fn unsupported() -> EngineError {
    EngineError::UnsupportedPlatform(
        "php backend is a skeleton: php.net ships only source tarballs (need \
         compilation); a static-php-cli GitHub-release backend is the lift \
         path. See src/backends/php.rs header"
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skeleton_errors_loudly_on_every_path() {
        let t = Target {
            os: "linux".into(),
            arch: "amd64".into(),
        };
        assert!(Php.resolve_version("8.4.1", &t).is_err());
        assert!(Php.artifact("8.4.1", &t).is_err());
        assert!(Php.locate_exe(&[], Path::new("/tmp"), "8.4.1", &t).is_err());
    }
}

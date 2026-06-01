//! The `ruby` backend — SKELETON, intentionally not registered.
//!
//! ## Why there is no clean hermetic install
//!
//! Unlike go/node/deno/zig, Ruby has **no official, portable, prebuilt
//! binary tarball** that skt could download → checksum → extract → run:
//!
//! - ruby-lang.org ships **source** tarballs (`ruby-3.4.1.tar.gz`), which
//!   require a compile (`./configure && make`) against system OpenSSL/yaml
//!   headers — not a download-and-run artifact, and not hermetic.
//! - The popular prebuilt distributions are third-party and not a stable,
//!   checksummed, per-(os,arch) asset matrix skt can rely on:
//!   - `ruby-build` / `rbenv` compile from source under the hood.
//!   - `ruby/setup-ruby`'s `rbenv-ruby` images are tied to specific CI
//!     runner images, not a general (os,arch) download.
//!   - flavorjones/`ruby-builder` & `rvm` binaries are unofficial.
//!
//! Delivering any of these would mean either running a compiler (out of the
//! engine's download/verify/extract model) or trusting an unofficial,
//! drifting asset set with no stable checksum source — i.e. shipping
//! something brittle. Per the task's "ship nothing broken" rule this backend
//! is a documented skeleton instead, and is **not** registered in
//! `native_backend`, so `skt install ruby` falls through to "unknown tool"
//! rather than to a half-working installer.
//!
//! ## What lifting the blocker would take
//!
//! Either (a) a `post_extract`/`custom_install` that compiles the source
//! tarball (adds a toolchain dependency + build time, breaks the
//! download-only model), or (b) adopting a specific official prebuilt asset
//! source once one exists with a per-(os,arch) checksum manifest. Both are
//! larger decisions than this change.

use std::path::{Path, PathBuf};

use crate::backends::Backend;
use crate::engine::{Artifact, EngineError, Target};

pub struct Ruby;

impl Backend for Ruby {
    fn name(&self) -> &str {
        "ruby"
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
        "ruby backend is a skeleton: no official portable prebuilt binary \
         to download/verify (only source tarballs that need compilation); \
         see src/backends/ruby.rs header"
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
        assert!(Ruby.resolve_version("3.4.1", &t).is_err());
        assert!(Ruby.artifact("3.4.1", &t).is_err());
        assert!(Ruby
            .locate_exe(&[], Path::new("/tmp"), "3.4.1", &t)
            .is_err());
    }
}

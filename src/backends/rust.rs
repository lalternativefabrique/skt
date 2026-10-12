//! The `rust` runtime backend. Uses the rustup-free dist tarballs from
//! `static.rust-lang.org`, in the same bespoke lane as `node`/`go`
//! (§3.2 of the design). No rustup, no musl — the portable `-gnu` glibc
//! build on Linux.
//!
//! ## Channel manifests
//!
//! Each channel has a TOML manifest at
//! `https://static.rust-lang.org/dist/channel-rust-<channel>.toml`, where
//! `<channel>` is `stable` or a version (`1.79`, `1.79.0`). The manifest
//! carries the concrete version and, per target triple, the combined
//! installer's url + sha256:
//! ```toml
//! [pkg.rust]
//! version = "1.96.0 (ac68faa20 2026-05-25)"
//! [pkg.rust.target.x86_64-unknown-linux-gnu]
//! available = true
//! url  = "https://static.rust-lang.org/dist/2026-05-28/rust-1.96.0-x86_64-unknown-linux-gnu.tar.gz"
//! hash = "b691a9e3…"
//! ```
//! Reading the manifest gives us both the resolved `x.y.z` and the asset,
//! so a pin like `1.79` or `stable` needs no separate version index.
//!
//! ## The tarball is an installer — option (a)
//!
//! `rust-<ver>-<triple>.tar.gz` is a multi-component *installer*: it unpacks
//! to `rust-<ver>-<triple>/{cargo,rustc,rust-std,…}/`, each with its own
//! `bin/` and an `install.sh`. We do NOT run `install.sh` (rootless, no
//! script execution). Instead `post_extract` assembles a unified
//! `<slot>/bin/` with symlinks into `cargo/bin/cargo`, `rustc/bin/rustc`
//! and `rustc/bin/rustdoc`. rustc/cargo canonicalize their own path to find
//! the sysroot, so the symlinked binaries resolve `lib/rustlib` correctly
//! (verified). The reported bin dir then contains both cargo and rustc.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::backends::Backend;
use crate::engine::extract::Archive;
use crate::engine::{checksum, http, Artifact, EngineError, Target};

const DIST_BASE: &str = "https://static.rust-lang.org/dist";

pub struct Rust;

impl Backend for Rust {
    fn name(&self) -> &str {
        "rust"
    }

    fn resolve_version(&self, requested: &str, target: &Target) -> Result<String, EngineError> {
        let pin = Pin::parse(requested)?;
        let channel = normalize_channel(pin.channel)?;
        let triple = rust_triple(&target.os, &target.arch)?;
        let body = http::fetch_string(&channel_url(&channel))?;
        let manifest = Manifest::parse(&body)?;
        manifest.target(&triple)?;
        for extra in &pin.targets {
            manifest.std_target(extra)?;
        }
        Ok(pin.with_version(&manifest.version()))
    }

    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError> {
        let version = Pin::parse(resolved)?.channel;
        let triple = rust_triple(&target.os, &target.arch)?;
        let body = http::fetch_string(&channel_url(version))?;
        let manifest = Manifest::parse(&body)?;
        let t = manifest.target(&triple)?;
        let filename = filename_from_url(&t.url).ok_or_else(|| {
            EngineError::Resolve(format!("rust manifest url has no filename: {}", t.url))
        })?;
        Ok(Artifact {
            url: t.url.clone(),
            sha256: t.hash.clone(),
            filename,
        })
    }

    /// Assemble a unified `<slot>/bin/` from the extracted installer tree.
    fn post_extract(
        &self,
        resolved: &str,
        target: &Target,
        _extracted: &[PathBuf],
        slot_dir: &Path,
    ) -> Result<(), EngineError> {
        let pin = Pin::parse(resolved)?;
        let triple = rust_triple(&target.os, &target.arch)?;
        let root = slot_dir.join(format!("rust-{}-{triple}", pin.channel));
        let bin = slot_dir.join("bin");
        std::fs::create_dir_all(&bin).map_err(EngineError::Io)?;

        link_into(&bin, &root.join("cargo").join("bin").join("cargo"), "cargo")?;
        link_into(&bin, &root.join("rustc").join("bin").join("rustc"), "rustc")?;
        // rustdoc ships under rustc/bin; symlink it too (best-effort: a
        // channel that lacks it is not a hard failure).
        let rustdoc = root.join("rustc").join("bin").join("rustdoc");
        if rustdoc.exists() {
            link_into(&bin, &rustdoc, "rustdoc")?;
        }

        // std ships as a separate component; graft its rlibs into rustc's sysroot.
        link_std_into_sysroot(&root, &root, &triple)?;

        if !pin.targets.is_empty() {
            let manifest = Manifest::parse(&http::fetch_string(&channel_url(pin.channel))?)?;
            for extra in &pin.targets {
                install_std(&manifest.std_target(extra)?.clone(), &root, slot_dir, extra)?;
            }
        }
        Ok(())
    }

    /// The unified bin dir holds rustc (and cargo); report rustc.
    fn locate_exe(
        &self,
        _extracted: &[PathBuf],
        slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        let rustc = slot_dir.join("bin").join("rustc");
        if rustc.exists() {
            return Ok(rustc);
        }
        Err(EngineError::Locate(format!(
            "rust: assembled bin/rustc not found under {}",
            slot_dir.display()
        )))
    }
}

/// Point rustc's sysroot at the std component's rlibs. rustc looks under
/// `rustc/lib/rustlib/<triple>/lib`, but std unpacks into the sibling
/// `rust-std-<triple>` component — symlink that lib dir into the sysroot.
fn link_std_into_sysroot(root: &Path, std_root: &Path, triple: &str) -> Result<(), EngineError> {
    let std_lib = std_root
        .join(format!("rust-std-{triple}"))
        .join("lib")
        .join("rustlib")
        .join(triple)
        .join("lib");
    if !std_lib.exists() {
        return Err(EngineError::Locate(format!(
            "rust: expected std component lib at {}",
            std_lib.display()
        )));
    }
    let target_dir = root.join("rustc").join("lib").join("rustlib").join(triple);
    std::fs::create_dir_all(&target_dir).map_err(EngineError::Io)?;
    let link = target_dir.join("lib");
    if link.exists() {
        return Ok(());
    }
    symlink(&std_lib, &link)
}

/// Download a cross-compilation `rust-std-<triple>` component and graft it
/// into the host toolchain's sysroot, which is what `rustup target add` does.
fn install_std(
    entry: &TargetEntry,
    root: &Path,
    slot_dir: &Path,
    triple: &str,
) -> Result<(), EngineError> {
    let filename = filename_from_url(&entry.url).ok_or_else(|| {
        EngineError::Resolve(format!(
            "rust-std manifest url has no filename: {}",
            entry.url
        ))
    })?;
    let tmp = tempfile::Builder::new()
        .prefix("skt-")
        .suffix(".download")
        .tempfile()
        .map_err(EngineError::Io)?;
    let actual = checksum::copy_hashed(http::fetch_reader(&entry.url)?, tmp.as_file())?;
    checksum::verify(&entry.hash, &actual)?;
    Archive::from_filename(&filename)?.extract(tmp.path(), slot_dir, &filename)?;
    let std_root = slot_dir.join(
        filename
            .trim_end_matches(".tar.gz")
            .trim_end_matches(".tar.xz"),
    );
    link_std_into_sysroot(root, &std_root, triple)
}

/// A rust pin with optional extra std targets: `1.96.0+wasm32-unknown-unknown`.
/// The targets ride in the version so they reach the cache key and every
/// caller (runner image, dev stack, pipeline tools) without new plumbing.
#[derive(Debug, PartialEq)]
struct Pin<'a> {
    channel: &'a str,
    targets: Vec<&'a str>,
}

impl<'a> Pin<'a> {
    fn parse(requested: &'a str) -> Result<Self, EngineError> {
        let mut parts = requested.trim().split('+');
        let channel = parts.next().unwrap_or_default();
        let mut targets: Vec<&str> = parts.collect();
        for t in &targets {
            let valid = !t.is_empty()
                && t.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                });
            if !valid {
                return Err(EngineError::Resolve(format!(
                    "rust: invalid target \"{t}\" in \"{requested}\""
                )));
            }
        }
        targets.sort_unstable();
        targets.dedup();
        Ok(Pin { channel, targets })
    }

    fn with_version(&self, version: &str) -> String {
        std::iter::once(version)
            .chain(self.targets.iter().copied())
            .collect::<Vec<_>>()
            .join("+")
    }
}

/// Create `bin/<name>` as a symlink to `target`, replacing any stale link.
/// Errors if the source binary is missing so a broken extract surfaces.
fn link_into(bin_dir: &Path, source: &Path, name: &str) -> Result<(), EngineError> {
    if !source.exists() {
        return Err(EngineError::Locate(format!(
            "rust: expected {} in extracted installer",
            source.display()
        )));
    }
    let link = bin_dir.join(name);
    let _ = std::fs::remove_file(&link);
    symlink(source, &link)
}

#[cfg(unix)]
fn symlink(source: &Path, link: &Path) -> Result<(), EngineError> {
    std::os::unix::fs::symlink(source, link).map_err(EngineError::Io)
}

#[cfg(not(unix))]
fn symlink(source: &Path, link: &Path) -> Result<(), EngineError> {
    // rust v1 targets unix runners; copy as a portable fallback elsewhere.
    std::fs::copy(source, link)
        .map(|_| ())
        .map_err(EngineError::Io)
}

/// `channel-rust-<channel>.toml` URL for a channel name (`stable`, `1.79`,
/// `1.79.0`).
fn channel_url(channel: &str) -> String {
    format!("{DIST_BASE}/channel-rust-{channel}.toml")
}

/// Normalize a requested pin to a channel name. `stable` passes through;
/// numeric pins (`1.79`, `1.79.0`) are their own channel manifest. `nightly`
/// and `beta` are deliberately rejected — v1 is stable + pinned releases.
fn normalize_channel(requested: &str) -> Result<String, EngineError> {
    let req = requested.trim();
    let lower = req.to_ascii_lowercase();
    if lower == "stable" {
        return Ok("stable".to_string());
    }
    if is_numeric_pin(req) {
        return Ok(req.to_string());
    }
    Err(EngineError::Resolve(format!(
        "rust: unrecognised channel \"{requested}\" (expected stable, x.y, or x.y.z)"
    )))
}

/// Remap the engine os/arch tokens to a Rust target triple. Linux uses
/// `-gnu` (not musl).
fn rust_triple(os: &str, arch: &str) -> Result<String, EngineError> {
    let triple = match (os, arch) {
        ("linux", "amd64") => "x86_64-unknown-linux-gnu",
        ("linux", "arm64") => "aarch64-unknown-linux-gnu",
        ("darwin", "amd64") => "x86_64-apple-darwin",
        ("darwin", "arm64") => "aarch64-apple-darwin",
        _ => {
            return Err(EngineError::UnsupportedPlatform(format!(
                "rust has no {os}/{arch} dist build"
            )))
        }
    };
    Ok(triple.to_string())
}

/// Last path segment of a url (the archive filename).
fn filename_from_url(url: &str) -> Option<String> {
    url.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// The slice of a rust channel manifest skt needs: the rust package's
/// version string and its per-target url+hash. Other `[pkg.*]` tables and
/// the manifest's component lists are ignored.
#[derive(Debug, Deserialize)]
struct Manifest {
    pkg: Pkg,
}

#[derive(Debug, Deserialize)]
struct Pkg {
    rust: RustPkg,
    #[serde(rename = "rust-std", default)]
    rust_std: Option<StdPkg>,
}

#[derive(Debug, Deserialize)]
struct StdPkg {
    #[serde(default)]
    target: std::collections::HashMap<String, TargetEntry>,
}

#[derive(Debug, Deserialize)]
struct RustPkg {
    version: String,
    #[serde(default)]
    target: std::collections::HashMap<String, TargetEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TargetEntry {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub hash: String,
}

impl Manifest {
    pub fn parse(body: &str) -> Result<Manifest, EngineError> {
        toml::from_str(body).map_err(|e| EngineError::Resolve(format!("rust manifest parse: {e}")))
    }

    /// The concrete `x.y.z`, stripping the trailing `(hash date)` detail
    /// from the manifest's `version` string.
    pub fn version(&self) -> String {
        self.pkg
            .rust
            .version
            .split_whitespace()
            .next()
            .unwrap_or(&self.pkg.rust.version)
            .to_string()
    }

    /// The target entry for `triple`, erroring if absent or unavailable.
    fn target(&self, triple: &str) -> Result<&TargetEntry, EngineError> {
        match self.pkg.rust.target.get(triple) {
            Some(t) if t.available && !t.url.is_empty() => Ok(t),
            Some(_) => Err(EngineError::UnsupportedPlatform(format!(
                "rust channel has no available build for {triple}"
            ))),
            None => Err(EngineError::UnsupportedPlatform(format!(
                "rust channel manifest lists no target {triple}"
            ))),
        }
    }
}

impl Manifest {
    /// The `rust-std` component for a cross-compilation triple.
    fn std_target(&self, triple: &str) -> Result<&TargetEntry, EngineError> {
        match self
            .pkg
            .rust_std
            .as_ref()
            .and_then(|p| p.target.get(triple))
        {
            Some(t) if t.available && !t.url.is_empty() => Ok(t),
            _ => Err(EngineError::UnsupportedPlatform(format!(
                "rust channel has no rust-std for target {triple}"
            ))),
        }
    }
}

fn is_numeric_pin(requested: &str) -> bool {
    let parts: Vec<&str> = requested.split('.').collect();
    parts.len() >= 2
        && parts.len() <= 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = include_str!("../../tests/fixtures/rust_channel_stable.toml");

    #[test]
    fn channel_normalization() {
        assert_eq!(normalize_channel("stable").unwrap(), "stable");
        assert_eq!(normalize_channel("STABLE").unwrap(), "stable");
        assert_eq!(normalize_channel("1.79").unwrap(), "1.79");
        assert_eq!(normalize_channel("1.79.0").unwrap(), "1.79.0");
        assert!(normalize_channel("nightly").is_err());
        assert!(normalize_channel("1").is_err());
        assert!(normalize_channel("garbage").is_err());
    }

    #[test]
    fn channel_url_composition() {
        assert_eq!(
            channel_url("stable"),
            "https://static.rust-lang.org/dist/channel-rust-stable.toml"
        );
        assert_eq!(
            channel_url("1.79.0"),
            "https://static.rust-lang.org/dist/channel-rust-1.79.0.toml"
        );
    }

    #[test]
    fn triple_remap() {
        assert_eq!(
            rust_triple("linux", "amd64").unwrap(),
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            rust_triple("linux", "arm64").unwrap(),
            "aarch64-unknown-linux-gnu"
        );
        assert_eq!(
            rust_triple("darwin", "arm64").unwrap(),
            "aarch64-apple-darwin"
        );
        assert_eq!(
            rust_triple("darwin", "amd64").unwrap(),
            "x86_64-apple-darwin"
        );
        assert!(rust_triple("windows", "amd64").is_err());
    }

    #[test]
    fn manifest_resolves_version_and_target() {
        let m = Manifest::parse(MANIFEST).unwrap();
        assert_eq!(m.version(), "1.96.0");
        let t = m.target("x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(
            t.url,
            "https://static.rust-lang.org/dist/2026-05-28/rust-1.96.0-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            t.hash,
            "b691a9e31b1e5498017be91155a1e7501eccf6437e7dc9ff1896e38aa1584dbf"
        );
    }

    #[test]
    fn manifest_rejects_unavailable_target() {
        let m = Manifest::parse(MANIFEST).unwrap();
        // The fixture marks this triple available = false.
        let err = m.target("aarch64-unknown-linux-gnu").unwrap_err();
        assert!(matches!(err, EngineError::UnsupportedPlatform(_)));
    }

    #[test]
    fn manifest_rejects_missing_target() {
        let m = Manifest::parse(MANIFEST).unwrap();
        assert!(m.target("riscv64-unknown-linux-gnu").is_err());
    }

    #[test]
    fn filename_from_url_takes_last_segment() {
        assert_eq!(
            filename_from_url(
                "https://static.rust-lang.org/dist/2026-05-28/rust-1.96.0-x86_64-unknown-linux-gnu.tar.gz"
            )
            .as_deref(),
            Some("rust-1.96.0-x86_64-unknown-linux-gnu.tar.gz")
        );
        assert_eq!(filename_from_url("https://x/").as_deref(), None);
    }

    // Real resolve+download+extract from static.rust-lang.org (~600MB).
    // Run with: cargo test -- --ignored
    #[test]
    #[ignore]
    fn install_rust_stable_over_network() {
        let target = Target::host().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let report = backends::install("rust", "stable", &target, tmp.path()).unwrap();
        assert!(report.bin.ends_with("bin/rustc"), "bin={}", report.bin);
        assert!(std::path::Path::new(&report.bin).exists());
        let cargo = std::path::Path::new(&report.bin_dir).join("cargo");
        assert!(cargo.exists(), "cargo missing in {}", report.bin_dir);
        assert!(!report.cached);

        let again = backends::install("rust", "stable", &target, tmp.path()).unwrap();
        assert!(again.cached);
    }

    #[test]
    fn pin_splits_extra_targets() {
        let p = Pin::parse(
            "1.96.0+wasm32-unknown-unknown+aarch64-linux-android+wasm32-unknown-unknown",
        )
        .unwrap();
        assert_eq!(p.channel, "1.96.0");
        assert_eq!(
            p.targets,
            vec!["aarch64-linux-android", "wasm32-unknown-unknown"]
        );
        assert_eq!(
            p.with_version("1.96.0"),
            "1.96.0+aarch64-linux-android+wasm32-unknown-unknown"
        );
        assert_eq!(
            Pin::parse("stable").unwrap().with_version("1.96.0"),
            "1.96.0"
        );
        assert!(Pin::parse("1.96.0+").is_err());
        assert!(Pin::parse("1.96.0+../x").is_err());
    }

    #[test]
    fn manifest_resolves_std_target() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let t = m.std_target("wasm32-unknown-unknown").unwrap();
        assert!(t
            .url
            .ends_with("rust-std-1.96.0-wasm32-unknown-unknown.tar.gz"));
        assert!(m.std_target("riscv64-unknown-linux-gnu").is_err());
    }

    #[test]
    #[ignore]
    fn install_rust_with_wasm_target_over_network() {
        let target = Target::host().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let report =
            backends::install("rust", "stable+wasm32-unknown-unknown", &target, tmp.path())
                .unwrap();
        let rustc = std::path::Path::new(&report.bin).canonicalize().unwrap();
        let sysroot = rustc.parent().unwrap().parent().unwrap();
        let wasm_lib = sysroot.join("lib/rustlib/wasm32-unknown-unknown/lib");
        assert!(wasm_lib.exists(), "missing {}", wasm_lib.display());
    }

    use crate::backends;
}

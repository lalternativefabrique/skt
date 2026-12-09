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

/// rustup's `minimal` profile plus the two tools every CI step runs. The
/// combined `rust-*` installer also carries docs, llvm-tools and
/// rust-analyzer: ~900 MB that no build reads. `rustc` is the engine's
/// artifact; `post_extract` fetches the rest.
const HOST_COMPONENTS: [&str; 5] = [
    "rustc",
    "cargo",
    "rust-std",
    "clippy-preview",
    "rustfmt-preview",
];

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
        for pkg in HOST_COMPONENTS {
            manifest.component(pkg, &triple)?;
        }
        for extra in &pin.targets {
            manifest.component("rust-std", extra)?;
        }
        Ok(pin.with_version(&manifest.version()?))
    }

    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError> {
        let version = Pin::parse(resolved)?.channel;
        let triple = rust_triple(&target.os, &target.arch)?;
        let body = http::fetch_string(&channel_url(version))?;
        let manifest = Manifest::parse(&body)?;
        let t = manifest.component("rustc", &triple)?;
        Ok(Artifact {
            url: t.download_url().to_string(),
            sha256: t.download_hash().to_string(),
            filename: t.filename()?,
        })
    }

    /// Fetch the remaining components and assemble them into the same
    /// `rust-<ver>-<triple>/<component>/` tree the combined installer
    /// unpacks to, so callers that reach into it keep working.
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
        std::fs::create_dir_all(&root).map_err(EngineError::Io)?;

        let manifest = Manifest::parse(&http::fetch_string(&channel_url(pin.channel))?)?;
        let rustc = manifest.component("rustc", &triple)?;
        merge_component(&slot_dir.join(archive_stem(&rustc.filename()?)), &root)?;
        for pkg in &HOST_COMPONENTS[1..] {
            install_component(manifest.component(pkg, &triple)?, slot_dir, &root)?;
        }
        for extra in &pin.targets {
            install_component(manifest.component("rust-std", extra)?, slot_dir, &root)?;
        }

        let bin = slot_dir.join("bin");
        std::fs::create_dir_all(&bin).map_err(EngineError::Io)?;
        link_into(&bin, &root.join("cargo").join("bin").join("cargo"), "cargo")?;
        link_into(&bin, &root.join("rustc").join("bin").join("rustc"), "rustc")?;
        let rustdoc = root.join("rustc").join("bin").join("rustdoc");
        if rustdoc.exists() {
            link_into(&bin, &rustdoc, "rustdoc")?;
        }

        link_std_into_sysroot(&root, &triple)?;
        for extra in &pin.targets {
            link_std_into_sysroot(&root, extra)?;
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

/// Point rustc's sysroot at a std component's rlibs. rustc looks under
/// `rustc/lib/rustlib/<triple>/lib`, but std unpacks into the sibling
/// `rust-std-<triple>` component — symlink that lib dir into the sysroot.
fn link_std_into_sysroot(root: &Path, triple: &str) -> Result<(), EngineError> {
    let std_lib = root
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

fn install_component(entry: &TargetEntry, slot_dir: &Path, root: &Path) -> Result<(), EngineError> {
    let filename = entry.filename()?;
    let tmp = tempfile::Builder::new()
        .prefix("skt-")
        .suffix(".download")
        .tempfile()
        .map_err(EngineError::Io)?;
    let actual = checksum::copy_hashed(http::fetch_reader(entry.download_url())?, tmp.as_file())?;
    checksum::verify(entry.download_hash(), &actual)?;
    Archive::from_filename(&filename)?.extract(tmp.path(), slot_dir, &filename)?;
    merge_component(&slot_dir.join(archive_stem(&filename)), root)
}

/// Move the component dirs an extracted `<pkg>-<ver>-<triple>/` installer
/// lists in its `components` file under `root`, then drop the installer.
fn merge_component(installer: &Path, root: &Path) -> Result<(), EngineError> {
    let listing = std::fs::read_to_string(installer.join("components")).map_err(|e| {
        EngineError::Locate(format!(
            "rust: no components file in {}: {e}",
            installer.display()
        ))
    })?;
    for name in listing.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let safe = !name.contains('/') && !name.contains('\\') && name != "." && name != "..";
        if !safe {
            return Err(EngineError::Locate(format!(
                "rust: invalid component name \"{name}\" in {}",
                installer.display()
            )));
        }
        std::fs::rename(installer.join(name), root.join(name)).map_err(EngineError::Io)?;
    }
    std::fs::remove_dir_all(installer).map_err(EngineError::Io)
}

fn archive_stem(filename: &str) -> &str {
    filename
        .trim_end_matches(".tar.gz")
        .trim_end_matches(".tar.xz")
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

/// Relative, so the tree still resolves once moved from staging into the slot.
#[cfg(unix)]
fn symlink(source: &Path, link: &Path) -> Result<(), EngineError> {
    let base = link.parent().unwrap_or(Path::new(""));
    std::os::unix::fs::symlink(relative_to(source, base), link).map_err(EngineError::Io)
}

#[cfg(unix)]
fn relative_to(path: &Path, base: &Path) -> PathBuf {
    let path: Vec<_> = path.components().collect();
    let base: Vec<_> = base.components().collect();
    let common = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
    let mut rel: PathBuf = base[common..].iter().map(|_| "..").collect();
    rel.extend(&path[common..]);
    rel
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

/// The slice of a rust channel manifest skt needs: each package's version
/// string and its per-target download. The manifest's profiles and
/// renames are ignored.
#[derive(Debug, Deserialize)]
struct Manifest {
    pkg: std::collections::HashMap<String, Package>,
}

#[derive(Debug, Deserialize)]
struct Package {
    #[serde(default)]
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
    #[serde(default)]
    pub xz_url: String,
    #[serde(default)]
    pub xz_hash: String,
}

impl TargetEntry {
    fn uses_xz(&self) -> bool {
        !self.xz_url.is_empty() && !self.xz_hash.is_empty()
    }

    fn download_url(&self) -> &str {
        if self.uses_xz() {
            &self.xz_url
        } else {
            &self.url
        }
    }

    fn download_hash(&self) -> &str {
        if self.uses_xz() {
            &self.xz_hash
        } else {
            &self.hash
        }
    }

    fn filename(&self) -> Result<String, EngineError> {
        filename_from_url(self.download_url()).ok_or_else(|| {
            EngineError::Resolve(format!(
                "rust manifest url has no filename: {}",
                self.download_url()
            ))
        })
    }
}

impl Manifest {
    pub fn parse(body: &str) -> Result<Manifest, EngineError> {
        toml::from_str(body).map_err(|e| EngineError::Resolve(format!("rust manifest parse: {e}")))
    }

    /// rustc's concrete `x.y.z`, without the trailing `(hash date)`.
    pub fn version(&self) -> Result<String, EngineError> {
        let version = self
            .pkg
            .get("rustc")
            .map(|p| p.version.as_str())
            .unwrap_or_default();
        version
            .split_whitespace()
            .next()
            .map(str::to_string)
            .ok_or_else(|| EngineError::Resolve("rust manifest has no rustc version".into()))
    }

    /// The download of package `pkg` for `triple`, erroring if absent or
    /// unavailable.
    fn component(&self, pkg: &str, triple: &str) -> Result<&TargetEntry, EngineError> {
        match self.pkg.get(pkg).and_then(|p| p.target.get(triple)) {
            Some(t) if t.available && !t.download_url().is_empty() => Ok(t),
            Some(_) => Err(EngineError::UnsupportedPlatform(format!(
                "rust channel has no available {pkg} for {triple}"
            ))),
            None => Err(EngineError::UnsupportedPlatform(format!(
                "rust channel manifest lists no {pkg} for {triple}"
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
    fn manifest_resolves_version_from_rustc() {
        let m = Manifest::parse(MANIFEST).unwrap();
        assert_eq!(m.version().unwrap(), "1.96.0");
    }

    #[test]
    fn component_prefers_xz_download() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let t = m.component("rustc", "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(
            t.download_url(),
            "https://static.rust-lang.org/dist/2026-05-28/rustc-1.96.0-x86_64-unknown-linux-gnu.tar.xz"
        );
        assert_eq!(
            t.download_hash(),
            "2222222222222222222222222222222222222222222222222222222222222222"
        );
        assert_eq!(
            t.filename().unwrap(),
            "rustc-1.96.0-x86_64-unknown-linux-gnu.tar.xz"
        );
    }

    #[test]
    fn component_falls_back_to_gz_without_xz() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let t = m.component("rustc", "aarch64-apple-darwin").unwrap();
        assert!(t
            .download_url()
            .ends_with("rustc-1.96.0-aarch64-apple-darwin.tar.gz"));
        assert_eq!(
            t.download_hash(),
            "3333333333333333333333333333333333333333333333333333333333333333"
        );
    }

    #[test]
    fn every_host_component_resolves() {
        let m = Manifest::parse(MANIFEST).unwrap();
        for pkg in HOST_COMPONENTS {
            m.component(pkg, "x86_64-unknown-linux-gnu")
                .unwrap_or_else(|e| panic!("{pkg}: {e}"));
        }
    }

    #[test]
    fn component_rejects_unavailable_target() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let err = m
            .component("rustc", "aarch64-unknown-linux-gnu")
            .unwrap_err();
        assert!(matches!(err, EngineError::UnsupportedPlatform(_)));
    }

    #[test]
    fn component_rejects_missing_target_or_package() {
        let m = Manifest::parse(MANIFEST).unwrap();
        assert!(m.component("rustc", "riscv64-unknown-linux-gnu").is_err());
        assert!(m
            .component("rust-docs", "x86_64-unknown-linux-gnu")
            .is_err());
    }

    fn fake_installer(slot: &Path, top: &str, components: &[&str]) -> PathBuf {
        let dir = slot.join(top);
        for c in components {
            std::fs::create_dir_all(dir.join(c).join("bin")).unwrap();
            std::fs::write(dir.join(c).join("bin").join("tool"), c).unwrap();
        }
        std::fs::write(dir.join("components"), components.join("\n") + "\n").unwrap();
        std::fs::write(dir.join("install.sh"), "").unwrap();
        dir
    }

    #[test]
    fn merge_component_moves_listed_dirs_and_drops_installer() {
        let slot = tempfile::tempdir().unwrap();
        let root = slot.path().join("rust-1.96.0-x86_64-unknown-linux-gnu");
        std::fs::create_dir_all(&root).unwrap();
        let installer = fake_installer(
            slot.path(),
            "clippy-1.96.0-x86_64-unknown-linux-gnu",
            &["clippy-preview"],
        );

        merge_component(&installer, &root).unwrap();

        assert_eq!(
            std::fs::read_to_string(root.join("clippy-preview/bin/tool")).unwrap(),
            "clippy-preview"
        );
        assert!(!installer.exists());
    }

    #[test]
    fn merge_component_rejects_a_name_escaping_the_root() {
        let slot = tempfile::tempdir().unwrap();
        let root = slot.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let installer = fake_installer(slot.path(), "evil", &["ok"]);
        std::fs::write(installer.join("components"), "../escape\n").unwrap();

        assert!(merge_component(&installer, &root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn assembled_links_survive_a_move_of_the_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join(".linux-amd64.staging-x");
        let root = staging.join("rust-1.96.0-x86_64-unknown-linux-gnu");
        let rustc = root.join("rustc/bin/rustc");
        std::fs::create_dir_all(rustc.parent().unwrap()).unwrap();
        std::fs::write(&rustc, "rustc").unwrap();
        let std_lib =
            root.join("rust-std-wasm32-unknown-unknown/lib/rustlib/wasm32-unknown-unknown/lib");
        std::fs::create_dir_all(&std_lib).unwrap();
        std::fs::write(std_lib.join("libcore.rlib"), "core").unwrap();
        let bin = staging.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        link_into(&bin, &rustc, "rustc").unwrap();
        link_std_into_sysroot(&root, "wasm32-unknown-unknown").unwrap();
        let slot = tmp.path().join("linux-amd64");
        std::fs::rename(&staging, &slot).unwrap();

        assert_eq!(
            std::fs::read_to_string(slot.join("bin/rustc")).unwrap(),
            "rustc"
        );
        let sysroot_lib = slot.join(
            "rust-1.96.0-x86_64-unknown-linux-gnu/rustc/lib/rustlib/wasm32-unknown-unknown/lib",
        );
        assert_eq!(
            std::fs::read_to_string(sysroot_lib.join("libcore.rlib")).unwrap(),
            "core"
        );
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

    // Real resolve+download+extract from static.rust-lang.org (~110MB).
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

        let rustc = std::path::Path::new(&report.bin).canonicalize().unwrap();
        let root = rustc.ancestors().nth(3).unwrap();
        for kept in ["rustc", "cargo", "clippy-preview", "rustfmt-preview"] {
            assert!(
                root.join(kept).is_dir(),
                "{kept} missing in {}",
                root.display()
            );
        }
        for dropped in ["rust-docs", "llvm-tools-preview", "rust-analyzer-preview"] {
            assert!(!root.join(dropped).exists(), "{dropped} installed");
        }

        let src = tmp.path().join("hello.rs");
        std::fs::write(&src, "fn main() { println!(\"hello\"); }").unwrap();
        let out = tmp.path().join("hello");
        let status = std::process::Command::new(&report.bin)
            .arg(&src)
            .arg("-o")
            .arg(&out)
            .status()
            .unwrap();
        assert!(status.success());
        let run = std::process::Command::new(&out).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&run.stdout), "hello\n");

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
    fn component_resolves_std_target() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let t = m.component("rust-std", "wasm32-unknown-unknown").unwrap();
        assert!(t
            .download_url()
            .ends_with("rust-std-1.96.0-wasm32-unknown-unknown.tar.gz"));
        assert!(m
            .component("rust-std", "riscv64-unknown-linux-gnu")
            .is_err());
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

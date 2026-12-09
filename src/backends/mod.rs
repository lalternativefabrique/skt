//! The `Backend` trait — the contract every tool installer implements —
//! plus the install/resolve orchestration shared across backends and the
//! name → backend lookup.

pub mod deno;
pub mod dotnet;
pub mod go;
pub mod goinstall;
pub mod node;
pub mod php;
pub mod pnpm;
pub mod python;
pub mod ruby;
pub mod rust;
pub mod toml_backend;
pub mod zig;

use std::path::{Path, PathBuf};

use crate::engine::cache::Slot;
use crate::engine::extract::Archive;
use crate::engine::reporter::{InstallReport, ResolveReport};
use crate::engine::{checksum, http, Artifact, EngineError, Target};

/// A tool installer. The engine drives HTTP/hash/extract/cache; a backend
/// only answers "where + which asset" for a given resolved version.
pub trait Backend {
    /// Canonical tool name (the registry key).
    fn name(&self) -> &str;

    /// Resolve a (possibly partial) version pin to a concrete version,
    /// using whatever upstream index the backend owns.
    fn resolve_version(&self, requested: &str, target: &Target) -> Result<String, EngineError>;

    /// Describe the artifact (url + sha256 + filename) for a resolved
    /// version on a target.
    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError>;

    /// Locate the executable among the paths produced by extraction. The
    /// `target` is supplied so a backend whose exe-path carries `{os}` /
    /// `{arch}` / `{version}` tokens can render them before matching (the
    /// declarative TOML backend relies on this for raw downloads whose
    /// asset name encodes the platform, e.g. `buf-{os}-{arch}`).
    fn locate_exe(
        &self,
        extracted: &[PathBuf],
        slot_dir: &Path,
        resolved: &str,
        target: &Target,
    ) -> Result<PathBuf, EngineError>;

    /// Fully own the install for a resolved version, bypassing the engine's
    /// download → verify → extract → locate flow. Returns `None` by default
    /// so most backends use the shared path; a backend that doesn't fetch an
    /// archive (e.g. `go-install`, which compiles via `go install`) returns
    /// `Some(bin_path)`. The backend writes into `slot_dir` and returns the
    /// produced binary path; the engine still writes the cache marker.
    /// `cache_root` is supplied so a backend can install a sibling runtime
    /// (go-install bootstraps `go` under the same cache).
    fn custom_install(
        &self,
        _resolved: &str,
        _target: &Target,
        _slot_dir: &Path,
        _cache_root: &Path,
        _tags: &str,
    ) -> Option<Result<PathBuf, EngineError>> {
        None
    }

    /// Hook run after extraction, before `locate_exe`, for backends whose
    /// archive is a multi-component installer rather than a ready-to-run
    /// layout (e.g. `rust`, whose tarball ships an `install.sh`). The engine
    /// keeps owning download + checksum verification; this only assembles the
    /// extracted tree into a usable prefix. Default is a no-op.
    fn post_extract(
        &self,
        _resolved: &str,
        _target: &Target,
        _extracted: &[PathBuf],
        _slot_dir: &Path,
    ) -> Result<(), EngineError> {
        Ok(())
    }

    /// Hook run on a warm-cache hit, before the cached binary is reported, for
    /// a backend that writes a launcher of its own and must bring one written
    /// by an older skt up to date. Also run once a fresh install has moved
    /// into the slot: installs are built in a staging directory, so a file
    /// naming its own install path must be rewritten here. Default is a no-op.
    fn refresh_cached(
        &self,
        _resolved: &str,
        _target: &Target,
        _slot_dir: &Path,
        _cache_root: &Path,
    ) -> Result<(), EngineError> {
        Ok(())
    }
}

/// Look up a backend by tool name. A native (bespoke Rust) backend wins
/// over the declarative registry; otherwise we resolve a `<name>.toml`
/// recipe (external override dir, then embedded). An unknown tool with
/// no recipe is a hard, actionable error — there is no heuristic
/// fallback by design.
pub fn lookup(name: &str) -> Result<Box<dyn Backend>, EngineError> {
    if let Some(native) = native_backend(name) {
        return Ok(native);
    }
    let recipe = toml_backend::Recipe::resolve(name)?;
    Ok(Box::new(toml_backend::TomlBackend::new(recipe)))
}

/// Bespoke Rust backends, keyed by name. Returns `None` so the caller
/// falls through to the declarative registry.
fn native_backend(name: &str) -> Option<Box<dyn Backend>> {
    // NOTE: dotnet/ruby/php are intentionally NOT registered here. Their
    // modules carry working version resolution + asset metadata, but each
    // has an unresolved install blocker (dotnet: sha512 checksums the
    // sha256-only engine can't verify; ruby/php: no hermetic portable
    // tarball). Registering a backend that errors at install time would be
    // a broken tool, so they stay unwired until the blocker is lifted. See
    // each module's header.
    match name {
        "deno" => Some(Box::new(deno::Deno)),
        "go" => Some(Box::new(go::Go)),
        "node" => Some(Box::new(node::Node)),
        "pnpm" => Some(Box::new(pnpm::Pnpm)),
        "python" => Some(Box::new(python::Python)),
        "rust" => Some(Box::new(rust::Rust)),
        "zig" => Some(Box::new(zig::Zig)),
        "govulncheck" | "oasdiff" | "swag" | "gotestsum" | "migrate" => {
            Some(Box::new(goinstall::GoInstall::for_tool(name)?))
        }
        _ => None,
    }
}

/// Resolve a pin without installing.
pub fn resolve(name: &str, requested: &str, target: &Target) -> Result<ResolveReport, EngineError> {
    let backend = lookup(name)?;
    let resolved = backend.resolve_version(requested, target)?;
    Ok(ResolveReport {
        tool: name.to_string(),
        requested: requested.to_string(),
        resolved,
    })
}

/// Full install: resolve, warm-cache check, then under the slot lock
/// download+verify, extract and locate into a staging directory, renamed
/// into the slot with its marker. Network is skipped on a warm cache.
pub fn install(
    name: &str,
    requested: &str,
    target: &Target,
    cache_root: &Path,
) -> Result<InstallReport, EngineError> {
    install_tagged(name, requested, target, cache_root, "")
}

/// The cache slot's version segment. Without tags it is the resolved version
/// alone, so existing slots stay warm; with them it gains a suffix, which is
/// what keeps `migrate` built with postgres from being served to a caller
/// that asked for a plain one. Non-alphanumerics collapse to `-` because the
/// segment becomes a directory name.
fn slot_version(resolved: &str, tags: &str) -> String {
    if tags.is_empty() {
        return resolved.to_string();
    }
    let safe: String = tags
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("{resolved}+tags-{safe}")
}

/// `install`, with build tags for the backends that compile rather than
/// download. The tags are part of the cache key: a tool built with them is a
/// different binary from one built without, and sharing a slot would serve
/// whichever was installed first.
pub fn install_tagged(
    name: &str,
    requested: &str,
    target: &Target,
    cache_root: &Path,
    tags: &str,
) -> Result<InstallReport, EngineError> {
    let backend = lookup(name)?;
    install_with(backend.as_ref(), name, requested, target, cache_root, tags)
}

fn install_with(
    backend: &dyn Backend,
    name: &str,
    requested: &str,
    target: &Target,
    cache_root: &Path,
    tags: &str,
) -> Result<InstallReport, EngineError> {
    let resolved = backend.resolve_version(requested, target)?;
    let slot = Slot::new(
        cache_root,
        name,
        &slot_version(&resolved, tags),
        &target.os,
        &target.arch,
    );

    if let Some(bin) = slot.cached_bin() {
        backend.refresh_cached(&resolved, target, slot.dir(), cache_root)?;
        return Ok(InstallReport::new(name, requested, &resolved, &bin, true));
    }

    let locked = slot.lock()?;
    if let Some(bin) = locked.cached_bin() {
        backend.refresh_cached(&resolved, target, slot.dir(), cache_root)?;
        return Ok(InstallReport::new(name, requested, &resolved, &bin, true));
    }

    let staging = locked.stage()?;
    let staged_bin = build(backend, &resolved, target, staging.path(), cache_root, tags)?;
    let bin = locked.commit(staging, &staged_bin)?;
    backend.refresh_cached(&resolved, target, slot.dir(), cache_root)?;
    Ok(InstallReport::new(name, requested, &resolved, &bin, false))
}

/// Build the install into `dir` and return the binary's path inside it.
fn build(
    backend: &dyn Backend,
    resolved: &str,
    target: &Target,
    dir: &Path,
    cache_root: &Path,
    tags: &str,
) -> Result<PathBuf, EngineError> {
    if let Some(result) = backend.custom_install(resolved, target, dir, cache_root, tags) {
        return result;
    }

    let artifact = backend.artifact(resolved, target)?;
    let format = Archive::from_filename(&artifact.filename)?;

    let tmp = tempfile::Builder::new()
        .prefix("skt-")
        .suffix(".download")
        .tempfile()
        .map_err(EngineError::Io)?;
    let reader = http::fetch_reader(&artifact.url)?;
    let actual = checksum::copy_hashed(reader, tmp.as_file())?;
    checksum::verify(&artifact.sha256, &actual)?;

    // For a raw (uncompressed) binary the download filename is the binary
    // name; container formats ignore the hint.
    let extracted = format.extract(tmp.path(), dir, &artifact.filename)?;
    // Multi-component installers (rust) assemble the extracted tree here.
    backend.post_extract(resolved, target, &extracted, dir)?;
    backend.locate_exe(&extracted, dir, resolved, target)
}

#[cfg(test)]
mod slot_version_tests {
    use super::slot_version;

    #[test]
    fn an_untagged_slot_keeps_the_bare_version() {
        assert_eq!(slot_version("4.19.1", ""), "4.19.1");
    }

    /// Two tag sets must not share a slot: whichever installed first would be
    /// served to both.
    #[test]
    fn tags_separate_slots() {
        let a = slot_version("4.19.1", "postgres");
        let b = slot_version("4.19.1", "mysql");
        assert_ne!(a, b);
        assert_ne!(a, slot_version("4.19.1", ""));
    }

    /// The segment becomes a directory name, so a comma-separated list must
    /// not smuggle a separator into the path.
    #[test]
    fn tag_list_is_path_safe() {
        let v = slot_version("4.19.1", "postgres,mysql");
        assert!(!v.contains(','));
        assert!(!v.contains('/'));
    }
}

#[cfg(test)]
mod install_tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use sha2::{Digest, Sha256};

    use super::{install_with, Backend};
    use crate::engine::{Artifact, EngineError, Target};

    const ARCHIVE: &str = "fake-1.0.0.tar.gz";

    fn target() -> Target {
        Target {
            os: "linux".into(),
            arch: "amd64".into(),
        }
    }

    fn version_dir(cache: &Path) -> PathBuf {
        cache.join("fake").join("1.0.0")
    }

    fn slot_dir(cache: &Path) -> PathBuf {
        version_dir(cache).join("linux-amd64")
    }

    fn tarball() -> Vec<u8> {
        let data = b"#!/bin/sh\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        builder
            .append_data(&mut header, "fake-1.0.0/comp/bin/fake", &data[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn serve(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(&body);
            }
        });
        format!("http://{addr}/{ARCHIVE}")
    }

    /// Lays its archive out the way the rust backend does: post_extract moves
    /// a component dir under a root, which fails on a leftover non-empty one.
    struct ArchiveTool {
        url: String,
        sha256: String,
        interrupt: AtomicBool,
    }

    impl ArchiveTool {
        fn new() -> Self {
            let body = tarball();
            Self {
                sha256: format!("{:x}", Sha256::digest(&body)),
                url: serve(body),
                interrupt: AtomicBool::new(false),
            }
        }
    }

    impl Backend for ArchiveTool {
        fn name(&self) -> &str {
            "fake"
        }

        fn resolve_version(&self, requested: &str, _: &Target) -> Result<String, EngineError> {
            Ok(requested.to_string())
        }

        fn artifact(&self, _: &str, _: &Target) -> Result<Artifact, EngineError> {
            Ok(Artifact {
                url: self.url.clone(),
                sha256: self.sha256.clone(),
                filename: ARCHIVE.into(),
            })
        }

        fn post_extract(
            &self,
            _: &str,
            _: &Target,
            _: &[PathBuf],
            dir: &Path,
        ) -> Result<(), EngineError> {
            let root = dir.join("root");
            std::fs::create_dir_all(&root).map_err(EngineError::Io)?;
            if self.interrupt.swap(false, Ordering::SeqCst) {
                return Err(EngineError::Http(
                    "GET component: timed out reading response".into(),
                ));
            }
            std::fs::rename(dir.join("fake-1.0.0/comp"), root.join("comp")).map_err(EngineError::Io)
        }

        fn locate_exe(
            &self,
            _: &[PathBuf],
            dir: &Path,
            _: &str,
            _: &Target,
        ) -> Result<PathBuf, EngineError> {
            Ok(dir.join("root/comp/bin/fake"))
        }
    }

    fn install(
        backend: &dyn Backend,
        cache: &Path,
    ) -> Result<crate::engine::reporter::InstallReport, EngineError> {
        install_with(backend, "fake", "1.0.0", &target(), cache, "")
    }

    fn leftovers(cache: &Path) -> Vec<String> {
        std::fs::read_dir(version_dir(cache))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".staging-"))
            .collect()
    }

    #[test]
    fn a_partial_slot_from_an_interrupted_install_is_replaced() {
        let cache = tempfile::tempdir().unwrap();
        let partial = slot_dir(cache.path()).join("root/comp");
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("half-written"), "x").unwrap();
        let tool = ArchiveTool::new();

        let report = install(&tool, cache.path()).unwrap();

        assert!(!report.cached);
        assert_eq!(
            PathBuf::from(&report.bin),
            slot_dir(cache.path()).join("root/comp/bin/fake")
        );
        assert!(Path::new(&report.bin).is_file());
        assert!(!partial.join("half-written").exists());
        assert!(install(&tool, cache.path()).unwrap().cached);
    }

    #[test]
    fn an_interrupted_extraction_leaves_nothing_and_the_next_install_succeeds() {
        let cache = tempfile::tempdir().unwrap();
        let tool = ArchiveTool::new();
        tool.interrupt.store(true, Ordering::SeqCst);

        assert!(install(&tool, cache.path()).is_err());
        assert!(!slot_dir(cache.path()).exists());
        assert!(leftovers(cache.path()).is_empty());

        let report = install(&tool, cache.path()).unwrap();
        assert!(!report.cached);
        assert!(Path::new(&report.bin).is_file());
    }

    #[test]
    fn staging_left_by_a_killed_install_is_swept() {
        let cache = tempfile::tempdir().unwrap();
        let dead = version_dir(cache.path()).join(".linux-amd64.staging-dead");
        std::fs::create_dir_all(dead.join("root")).unwrap();
        let tool = ArchiveTool::new();

        install(&tool, cache.path()).unwrap();

        assert!(!dead.exists());
        assert!(leftovers(cache.path()).is_empty());
    }

    struct SlowBuild {
        builds: AtomicUsize,
    }

    impl Backend for SlowBuild {
        fn name(&self) -> &str {
            "fake"
        }

        fn resolve_version(&self, requested: &str, _: &Target) -> Result<String, EngineError> {
            Ok(requested.to_string())
        }

        fn artifact(&self, _: &str, _: &Target) -> Result<Artifact, EngineError> {
            unreachable!("custom_install owns the install")
        }

        fn locate_exe(
            &self,
            _: &[PathBuf],
            _: &Path,
            _: &str,
            _: &Target,
        ) -> Result<PathBuf, EngineError> {
            unreachable!("custom_install owns the install")
        }

        fn custom_install(
            &self,
            _: &str,
            _: &Target,
            dir: &Path,
            _: &Path,
            _: &str,
        ) -> Option<Result<PathBuf, EngineError>> {
            self.builds.fetch_add(1, Ordering::SeqCst);
            let bin = dir.join("bin/fake");
            std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
            std::fs::write(&bin, "half").unwrap();
            std::thread::sleep(Duration::from_millis(50));
            std::fs::write(&bin, "#!/bin/sh\n").unwrap();
            Some(Ok(bin))
        }
    }

    #[test]
    fn concurrent_installs_of_one_slot_build_it_once() {
        let cache = Arc::new(tempfile::tempdir().unwrap());
        let tool = Arc::new(SlowBuild {
            builds: AtomicUsize::new(0),
        });

        let reports: Vec<_> = (0..8)
            .map(|_| {
                let (cache, tool) = (cache.clone(), tool.clone());
                std::thread::spawn(move || install(tool.as_ref(), cache.path()).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();

        assert_eq!(tool.builds.load(Ordering::SeqCst), 1);
        assert_eq!(reports.iter().filter(|r| !r.cached).count(), 1);
        for r in &reports {
            assert_eq!(std::fs::read_to_string(&r.bin).unwrap(), "#!/bin/sh\n");
        }
        assert!(leftovers(cache.path()).is_empty());
    }
}

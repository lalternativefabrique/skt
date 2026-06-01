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

/// Full install: resolve, warm-cache check, download+verify, extract,
/// locate, write marker, report. Network is skipped on a warm cache.
pub fn install(
    name: &str,
    requested: &str,
    target: &Target,
    cache_root: &Path,
) -> Result<InstallReport, EngineError> {
    let backend = lookup(name)?;
    let resolved = backend.resolve_version(requested, target)?;
    let slot = Slot::new(cache_root, name, &resolved, &target.os, &target.arch);

    if let Some(bin) = slot.cached_bin() {
        return Ok(InstallReport::new(name, requested, &resolved, &bin, true));
    }

    // A backend that doesn't fetch an archive (go-install) owns the whole
    // install; the engine still writes the marker for warm-cache reuse.
    if let Some(result) = backend.custom_install(&resolved, target, slot.dir(), cache_root) {
        let bin = result?;
        slot.write_marker(&bin)?;
        return Ok(InstallReport::new(name, requested, &resolved, &bin, false));
    }

    let artifact = backend.artifact(&resolved, target)?;
    let format = Archive::from_filename(&artifact.filename)?;

    let tmp = tempfile::Builder::new()
        .prefix("skt-")
        .suffix(".download")
        .tempfile()
        .map_err(EngineError::Io)?;
    let reader = http::fetch_reader(&artifact.url)?;
    let actual = checksum::copy_hashed(reader, tmp.as_file())?;
    checksum::verify(&artifact.sha256, &actual)?;

    slot.prepare()?;
    // For a raw (uncompressed) binary the download filename is the binary
    // name; container formats ignore the hint.
    let extracted = format.extract(tmp.path(), slot.dir(), &artifact.filename)?;
    // Multi-component installers (rust) assemble the extracted tree here.
    backend.post_extract(&resolved, target, &extracted, slot.dir())?;
    let bin = backend.locate_exe(&extracted, slot.dir(), &resolved, target)?;
    slot.write_marker(&bin)?;

    Ok(InstallReport::new(name, requested, &resolved, &bin, false))
}

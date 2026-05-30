//! The `Backend` trait — the contract every tool installer implements —
//! plus the install/resolve orchestration shared across backends and the
//! name → backend lookup.

pub mod go;
pub mod node;
pub mod toml_backend;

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

    /// Locate the executable among the paths produced by extraction.
    fn locate_exe(&self, extracted: &[PathBuf], slot_dir: &Path) -> Result<PathBuf, EngineError>;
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
    match name {
        "go" => Some(Box::new(go::Go)),
        "node" => Some(Box::new(node::Node)),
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
    let bin = backend.locate_exe(&extracted, slot.dir())?;
    slot.write_marker(&bin)?;

    Ok(InstallReport::new(name, requested, &resolved, &bin, false))
}

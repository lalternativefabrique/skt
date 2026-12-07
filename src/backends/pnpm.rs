//! The `pnpm` backend. pnpm is an npm-ecosystem tool, so skt installs it the
//! way the ecosystem itself sanctions: through **corepack**, which ships with
//! every node distribution. We do NOT download a standalone pnpm binary.
//!
//! ## Why corepack, and how it stays autonomous
//!
//! pnpm depends on node. Like `go-install` bootstraps its own `go`, this
//! backend bootstraps (or reuses) a node runtime via the existing `node`
//! backend under the SAME skt cache (`NODE_VERSION` pinned below). node's
//! bin dir carries `corepack`.
//!
//! `corepack install -g pnpm@<resolved>` materializes the real pnpm package
//! (its `dist/` + a `bin/pnpm.cjs` node entrypoint) under a skt-owned
//! `COREPACK_HOME` inside the tool's cache slot — never the user's home. We
//! then write a tiny shim `<slot>/bin/pnpm` that runs that `pnpm.cjs` on the
//! `node` first on PATH, so pnpm runs on the node the project pinned next to
//! it (its engines check reads its own runtime). With no node on PATH the shim
//! falls back to the CACHED node by absolute path, so `<slot>/bin/pnpm
//! --version` still runs with no host node and no user COREPACK_HOME. corepack's
//! own shims are deliberately NOT used: they re-exec corepack.
//!
//! ## Version resolution
//!
//! corepack could resolve `pnpm@11` itself, but the skt contract keys the
//! cache by a concrete resolved version and reports it as JSON, so we resolve
//! exactly. We query the npm registry metadata
//! `https://registry.npmjs.org/pnpm` (one document with `dist-tags` +
//! `versions`) and pick:
//! - full `11.3.0`   → validated against `versions`.
//! - partial `11` / `11.3` → highest stable `11.x.y` / `11.3.y`.
//! - `latest`        → the `dist-tags.latest`.
//!
//! Pre-release versions (`-alpha`, `-beta`, `-dev`, …) are excluded from
//! partial-pin resolution; a full pin to one still works if it exists.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::backends::{self, Backend};
use crate::engine::cache::Slot;
use crate::engine::{http, EngineError, Target};

/// The node runtime skt runs corepack with. A current LTS line; bump
/// deliberately like any other pin. corepack is bundled with node, so this
/// version only needs to be recent enough to ship a working corepack.
const NODE_VERSION: &str = "22.16.0";

/// npm registry metadata document for the pnpm package.
const REGISTRY_URL: &str = "https://registry.npmjs.org/pnpm";

pub struct Pnpm;

impl Backend for Pnpm {
    fn name(&self) -> &str {
        "pnpm"
    }

    fn resolve_version(&self, requested: &str, _target: &Target) -> Result<String, EngineError> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(EngineError::Resolve("empty pnpm version".into()));
        }
        let body = http::fetch_string(REGISTRY_URL)?;
        let meta = Metadata::parse(&body)?;
        resolve(&meta, requested)
    }

    /// Unused: corepack owns the install via `custom_install`.
    fn artifact(
        &self,
        _resolved: &str,
        _target: &Target,
    ) -> Result<crate::engine::Artifact, EngineError> {
        Err(EngineError::Resolve(
            "pnpm installs via corepack, it has no downloadable artifact".into(),
        ))
    }

    fn locate_exe(
        &self,
        _extracted: &[PathBuf],
        _slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        Err(EngineError::Locate(
            "pnpm is located by custom_install, not extraction".into(),
        ))
    }

    fn custom_install(
        &self,
        resolved: &str,
        target: &Target,
        slot_dir: &Path,
        cache_root: &Path,
        _tags: &str,
    ) -> Option<Result<PathBuf, EngineError>> {
        Some(install_via_corepack(resolved, target, slot_dir, cache_root))
    }

    fn refresh_cached(
        &self,
        resolved: &str,
        target: &Target,
        slot_dir: &Path,
        cache_root: &Path,
    ) -> Result<(), EngineError> {
        let (node_bin, _) = ensure_node(cache_root, target)?;
        let entrypoint = pnpm_entrypoint(&slot_dir.join("corepack"), resolved)?;
        write_shim(slot_dir, &node_bin, &entrypoint).map(|_| ())
    }
}

/// Drive corepack to materialize pnpm@resolved under the slot, then write a
/// self-contained shim and return its path.
fn install_via_corepack(
    resolved: &str,
    target: &Target,
    slot_dir: &Path,
    cache_root: &Path,
) -> Result<PathBuf, EngineError> {
    let (node_bin, corepack_bin) = ensure_node(cache_root, target)?;

    std::fs::create_dir_all(slot_dir).map_err(EngineError::Io)?;
    let corepack_home = slot_dir.join("corepack");
    std::fs::create_dir_all(&corepack_home).map_err(EngineError::Io)?;

    let node_bin_dir = node_bin.parent().ok_or_else(|| {
        EngineError::Locate(format!("node binary has no parent: {}", node_bin.display()))
    })?;

    // corepack is itself a node script; run it with the cached node on PATH
    // and COREPACK_HOME redirected into our slot.
    let spec = format!("pnpm@{resolved}");
    let mut cmd = Command::new(&corepack_bin);
    cmd.arg("install").arg("-g").arg(&spec);
    apply_node_env(&mut cmd, node_bin_dir, &corepack_home);

    let out = cmd
        .output()
        .map_err(|e| EngineError::Http(format!("exec corepack install -g {spec}: {e}")))?;
    if !out.status.success() {
        return Err(EngineError::Resolve(format!(
            "corepack install -g {spec} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }

    let entrypoint = pnpm_entrypoint(&corepack_home, resolved)?;
    write_shim(slot_dir, &node_bin, &entrypoint)
}

/// The PATH + COREPACK_HOME env a corepack invocation needs: the cached
/// node's bin dir first on PATH (corepack's shebang resolves `node` there)
/// and COREPACK_HOME inside the skt slot so nothing touches the user's home.
fn apply_node_env(cmd: &mut Command, node_bin_dir: &Path, corepack_home: &Path) {
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut entries = vec![node_bin_dir.to_path_buf()];
    entries.extend(std::env::split_paths(&existing));
    let path = std::env::join_paths(entries).unwrap_or(existing);
    cmd.env("PATH", path).env("COREPACK_HOME", corepack_home);
}

/// Locate the `pnpm.cjs` node entrypoint corepack materialized for this
/// version. corepack lays it out at
/// `<COREPACK_HOME>/v1/pnpm/<version>/bin/pnpm.cjs`.
fn pnpm_entrypoint(corepack_home: &Path, resolved: &str) -> Result<PathBuf, EngineError> {
    let cjs = corepack_home
        .join("v1")
        .join("pnpm")
        .join(resolved)
        .join("bin")
        .join("pnpm.cjs");
    if cjs.exists() {
        return Ok(cjs);
    }
    Err(EngineError::Locate(format!(
        "corepack did not produce a pnpm entrypoint at {}",
        cjs.display()
    )))
}

/// Write `<slot>/bin/pnpm`, leaving an up-to-date one untouched. Returns the
/// shim path.
fn write_shim(slot_dir: &Path, node_bin: &Path, entrypoint: &Path) -> Result<PathBuf, EngineError> {
    let bin_dir = slot_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).map_err(EngineError::Io)?;
    let shim = bin_dir.join("pnpm");
    let script = shim_script(node_bin, entrypoint);
    if std::fs::read_to_string(&shim).ok().as_deref() != Some(script.as_str()) {
        std::fs::write(&shim, script.as_bytes()).map_err(EngineError::Io)?;
    }
    set_executable(&shim)?;
    Ok(shim)
}

fn shim_script(node_bin: &Path, entrypoint: &Path) -> String {
    let cjs = entrypoint.display();
    format!(
        "#!/bin/sh\n\
         if command -v node >/dev/null 2>&1; then exec node \"{cjs}\" \"$@\"; fi\n\
         exec \"{}\" \"{cjs}\" \"$@\"\n",
        node_bin.display()
    )
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), EngineError> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .map_err(EngineError::Io)?
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).map_err(EngineError::Io)
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), EngineError> {
    Ok(())
}

/// Resolve+install the pinned node runtime under the same cache. Returns the
/// node binary path and the corepack binary path (both in node's bin dir).
fn ensure_node(cache_root: &Path, target: &Target) -> Result<(PathBuf, PathBuf), EngineError> {
    let slot = Slot::new(cache_root, "node", NODE_VERSION, &target.os, &target.arch);
    let node_bin = match slot.cached_bin() {
        Some(bin) => bin,
        None => {
            let report = backends::install("node", NODE_VERSION, target, cache_root)?;
            PathBuf::from(report.bin)
        }
    };
    let bin_dir = node_bin.parent().ok_or_else(|| {
        EngineError::Locate(format!("node binary has no parent: {}", node_bin.display()))
    })?;
    let corepack = bin_dir.join("corepack");
    if !corepack.exists() {
        return Err(EngineError::Locate(format!(
            "node {NODE_VERSION} ships no corepack at {}",
            corepack.display()
        )));
    }
    Ok((node_bin, corepack))
}

/// The npm registry metadata slice skt needs: dist-tags plus the set of
/// published version strings. The full document is large; serde ignores the
/// rest.
#[derive(Debug, Deserialize)]
struct Metadata {
    #[serde(rename = "dist-tags", default)]
    dist_tags: std::collections::HashMap<String, String>,
    #[serde(default)]
    versions: std::collections::HashMap<String, serde_json::Value>,
}

impl Metadata {
    fn parse(body: &str) -> Result<Metadata, EngineError> {
        serde_json::from_str(body)
            .map_err(|e| EngineError::Resolve(format!("pnpm registry parse: {e}")))
    }
}

/// Resolve a (possibly partial / aliased) pnpm pin against registry metadata.
fn resolve(meta: &Metadata, requested: &str) -> Result<String, EngineError> {
    let req = requested.trim();
    let lower = req.to_ascii_lowercase();

    // dist-tag aliases (latest, next, …) map straight through.
    if let Some(v) = meta.dist_tags.get(&lower) {
        return Ok(v.clone());
    }

    // Any published version pinned verbatim is honored — including a
    // pre-release like `11.6.0-beta.0`, which is not a bare numeric pin.
    if meta.versions.contains_key(req) {
        return Ok(req.to_string());
    }

    if !is_numeric_pin(req) {
        return Err(EngineError::Resolve(format!(
            "pnpm: unrecognised or unpublished version \"{requested}\" (expected x[.y[.z]] or a dist-tag like latest)"
        )));
    }

    // Full x.y.z that wasn't found above is simply not published.
    if req.split('.').count() == 3 {
        return Err(EngineError::Resolve(format!(
            "pnpm: no published version \"{requested}\""
        )));
    }

    // Partial x / x.y: highest STABLE version sharing the dotted prefix.
    let mut matches: Vec<(u64, u64, u64)> = meta
        .versions
        .keys()
        .filter(|v| is_stable(v))
        .filter(|v| version_has_prefix(v, req))
        .filter_map(|v| parse_triple(v))
        .collect();
    matches.sort_unstable();
    match matches.last() {
        Some((a, b, c)) => Ok(format!("{a}.{b}.{c}")),
        None => Err(EngineError::Resolve(format!(
            "pnpm: no stable release matches \"{requested}\""
        ))),
    }
}

/// True if every dotted component is numeric (`11`, `11.3`, `11.3.0`).
fn is_numeric_pin(requested: &str) -> bool {
    let parts: Vec<&str> = requested.split('.').collect();
    parts.len() <= 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// A stable semver has no pre-release suffix (no `-`).
fn is_stable(version: &str) -> bool {
    !version.contains('-')
}

/// `11` matches `11.3.0`; `11.3` matches `11.3.0` but not `11.30.0`.
fn version_has_prefix(version: &str, prefix: &str) -> bool {
    let vp: Vec<&str> = version.split('.').collect();
    let pp: Vec<&str> = prefix.split('.').collect();
    if pp.len() > vp.len() {
        return false;
    }
    vp.iter().zip(pp.iter()).all(|(v, p)| v == p)
}

fn parse_triple(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    Some((a, b, c))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../tests/fixtures/pnpm_registry.json");

    fn meta() -> Metadata {
        Metadata::parse(FIXTURE).unwrap()
    }

    #[test]
    fn resolves_full_pin() {
        assert_eq!(resolve(&meta(), "11.3.0").unwrap(), "11.3.0");
    }

    #[test]
    fn resolves_partial_major_to_highest_stable() {
        // Fixture 11.x stable: 11.0.0, 11.3.0, 11.4.0, 11.5.0 (+ prereleases
        // and 12.0.0 excluded). `11` → 11.5.0.
        assert_eq!(resolve(&meta(), "11").unwrap(), "11.5.0");
    }

    #[test]
    fn resolves_partial_minor_to_highest_patch() {
        assert_eq!(resolve(&meta(), "11.3").unwrap(), "11.3.0");
    }

    #[test]
    fn partial_excludes_prereleases() {
        // `11.6` has only a beta in the fixture; partial resolution skips it.
        assert!(resolve(&meta(), "11.6").is_err());
    }

    #[test]
    fn resolves_latest_dist_tag() {
        assert_eq!(resolve(&meta(), "latest").unwrap(), "11.5.0");
        assert_eq!(resolve(&meta(), "LATEST").unwrap(), "11.5.0");
    }

    #[test]
    fn full_prerelease_pin_is_honored() {
        assert!(resolve(&meta(), "11.6.0-beta.0").is_ok());
    }

    #[test]
    fn unknown_full_pin_errors() {
        let err = resolve(&meta(), "11.99.0").unwrap_err();
        assert!(err.to_string().contains("11.99.0"), "msg: {err}");
        assert!(matches!(err, EngineError::Resolve(_)));
    }

    #[test]
    fn garbage_pin_errors() {
        assert!(resolve(&meta(), "stable").is_err());
        assert!(resolve(&meta(), "11.x").is_err());
    }

    #[test]
    fn empty_version_errors() {
        let target = Target {
            os: "linux".into(),
            arch: "amd64".into(),
        };
        assert!(Pnpm.resolve_version("  ", &target).is_err());
    }

    #[cfg(unix)]
    fn fake_node(dir: &Path, says: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let node = dir.join("node");
        std::fs::write(&node, format!("#!/bin/sh\necho {says} \"$1\"\n")).unwrap();
        set_executable(&node).unwrap();
        node
    }

    #[cfg(unix)]
    fn run_shim(shim: &Path, path: &Path) -> String {
        let out = std::process::Command::new(shim)
            .env_clear()
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr={:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn shim_runs_pnpm_on_the_node_first_on_path() {
        let tmp = tempfile::tempdir().unwrap();
        let pinned = fake_node(&tmp.path().join("pinned"), "pinned");
        let project = tmp.path().join("project");
        fake_node(&project, "project");
        let cjs = tmp.path().join("corepack/v1/pnpm/11.3.0/bin/pnpm.cjs");
        let shim = write_shim(tmp.path(), &pinned, &cjs).unwrap();
        assert_eq!(
            run_shim(&shim, &project),
            format!("project {}", cjs.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn shim_falls_back_to_the_cached_node_with_none_on_path() {
        let tmp = tempfile::tempdir().unwrap();
        let pinned = fake_node(&tmp.path().join("pinned"), "pinned");
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let cjs = tmp.path().join("corepack/v1/pnpm/11.3.0/bin/pnpm.cjs");
        let shim = write_shim(tmp.path(), &pinned, &cjs).unwrap();
        assert_eq!(run_shim(&shim, &empty), format!("pinned {}", cjs.display()));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&shim).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "shim must be executable");
    }

    #[cfg(unix)]
    #[test]
    fn a_cache_hit_rewrites_a_shim_pinned_to_the_cached_node() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let target = Target {
            os: "linux".into(),
            arch: "amd64".into(),
        };
        let node_slot = Slot::new(cache, "node", NODE_VERSION, &target.os, &target.arch);
        let node = fake_node(&node_slot.dir().join("bin"), "pinned");
        std::fs::write(node_slot.dir().join("bin/corepack"), b"").unwrap();
        node_slot.write_marker(&node).unwrap();

        let slot = Slot::new(cache, "pnpm", "11.3.0", &target.os, &target.arch);
        let cjs = slot.dir().join("corepack/v1/pnpm/11.3.0/bin/pnpm.cjs");
        std::fs::create_dir_all(cjs.parent().unwrap()).unwrap();
        std::fs::write(&cjs, b"").unwrap();
        let shim = slot.dir().join("bin/pnpm");
        std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
                node.display(),
                cjs.display()
            ),
        )
        .unwrap();

        Pnpm.refresh_cached("11.3.0", &target, slot.dir(), cache)
            .unwrap();

        let project = tmp.path().join("project");
        fake_node(&project, "project");
        assert_eq!(
            run_shim(&shim, &project),
            format!("project {}", cjs.display())
        );
    }

    #[test]
    fn entrypoint_path_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("corepack");
        let cjs = home.join("v1/pnpm/11.3.0/bin/pnpm.cjs");
        std::fs::create_dir_all(cjs.parent().unwrap()).unwrap();
        std::fs::write(&cjs, b"// shim").unwrap();
        assert_eq!(pnpm_entrypoint(&home, "11.3.0").unwrap(), cjs);
        assert!(pnpm_entrypoint(&home, "11.4.0").is_err());
    }

    // Real corepack install + autonomous `pnpm --version`. Network + node
    // bootstrap. Run with: cargo test -- --ignored
    #[test]
    #[ignore]
    fn install_pnpm_over_network() {
        let target = Target::host().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let report = backends::install("pnpm", "11.3.0", &target, tmp.path()).unwrap();
        assert_eq!(report.resolved, "11.3.0");
        assert!(report.bin.ends_with("bin/pnpm"), "bin={}", report.bin);
        assert!(!report.cached);

        // Autonomy: run the shim with a minimal environment.
        let out = std::process::Command::new(&report.bin)
            .arg("--version")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr={:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "11.3.0");

        let again = backends::install("pnpm", "11.3.0", &target, tmp.path()).unwrap();
        assert!(again.cached);
    }
}

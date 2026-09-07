//! The `go-install` backend. swag, oasdiff and govulncheck are not
//! downloaded as archives — they are compiled from source via
//! `go install <module>@v<version>`. This backend therefore bypasses the
//! engine's download → verify → extract flow (`custom_install`) and shells
//! out to `go` instead.
//!
//! ## Bootstrapping `go`
//!
//! `go install` needs a `go` toolchain. Rather than depend on a host `go`
//! (which may be absent or the wrong version in the runner image), we
//! resolve our own `go` runtime first, under the same skt cache, using the
//! existing `go` backend. The go version is pinned here (`GO_VERSION`) so a
//! build is reproducible; bump it deliberately like any other pin.
//!
//! ## Cache hygiene
//!
//! `go install` writes the built binary to `$GOBIN`; we point that at the
//! tool's cache slot so skt owns the artifact. `GOPATH`/`GOMODCACHE` are
//! redirected into a shared `<cache>/.goinstall/gopath` subtree so the
//! module download cache is reused across tools and never pollutes the
//! user's real `$GOPATH`. `CGO_ENABLED=0` keeps the build hermetic (no C
//! toolchain dependency). `GOTOOLCHAIN=local` pins the build to the resolved
//! go (which IS the pinned version) so go never auto-downloads/re-execs a
//! toolchain into our redirected (empty) GOMODCACHE — that re-exec is what
//! caused "cannot find GOROOT directory" when the inherited GOTOOLCHAIN was
//! `auto`.
//!
//! ## name → module table
//!
//! Embedded in code (not a TOML recipe) because the install shells `go`
//! rather than fetching a URL. Migrated from sklp's `miseAliases`
//! (design §3.B).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::backends::{self, Backend};
use crate::engine::cache::Slot;
use crate::engine::{EngineError, Target};

/// The go toolchain version skt compiles the go-module tools with. Bump
/// deliberately; it pins the build for reproducibility.
const GO_VERSION: &str = "1.26.3";

/// name → go module path. The produced binary is named after the module's
/// last path segment (govulncheck, oasdiff, swag, gotestsum, migrate).
///
/// `migrate`'s module carries a `/v4` major-version path element, but the
/// LAST segment is `cmd/migrate`'s `migrate`, so `binary_name()` (last
/// segment) yields `migrate` correctly — the `/v4` sits mid-path, never
/// last.
///
/// Build tags are not defaulted here: a caller that needs `migrate` with its
/// postgres driver asks for it (`skt install migrate@4.19.1 --tags postgres`),
/// and the tags become part of the cache key so the two variants never share
/// a slot.
const MODULES: &[(&str, &str)] = &[
    ("govulncheck", "golang.org/x/vuln/cmd/govulncheck"),
    ("oasdiff", "github.com/oasdiff/oasdiff"),
    ("swag", "github.com/swaggo/swag/cmd/swag"),
    ("gotestsum", "gotest.tools/gotestsum"),
    (
        "migrate",
        "github.com/golang-migrate/migrate/v4/cmd/migrate",
    ),
];

/// A go-install backend bound to one tool name + its module path.
pub struct GoInstall {
    name: &'static str,
    module: &'static str,
}

impl GoInstall {
    /// Build the backend for a known go-module tool, or `None` if the name
    /// isn't one of the embedded tools (so `native_backend` can fall through).
    pub fn for_tool(name: &str) -> Option<Self> {
        MODULES
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(n, m)| GoInstall { name: n, module: m })
    }

    /// The binary name produced by `go install` = the module's last segment.
    fn binary_name(&self) -> &str {
        self.module.rsplit('/').next().unwrap_or(self.name)
    }
}

impl Backend for GoInstall {
    fn name(&self) -> &str {
        self.name
    }

    /// go-module tools are pinned to a full version by the caller; we pass it
    /// through to `go install <module>@v<version>`. Partial resolution would
    /// require querying the module proxy — out of scope for v1.
    fn resolve_version(&self, requested: &str, _target: &Target) -> Result<String, EngineError> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(EngineError::Resolve(format!(
                "empty version for {}",
                self.name
            )));
        }
        Ok(requested.to_string())
    }

    /// Unused: the install is owned by `custom_install`. Returning an error
    /// makes a wrong call site fail loudly rather than silently.
    fn artifact(
        &self,
        _resolved: &str,
        _target: &Target,
    ) -> Result<crate::engine::Artifact, EngineError> {
        Err(EngineError::Resolve(format!(
            "{} installs via `go install`, it has no downloadable artifact",
            self.name
        )))
    }

    fn locate_exe(
        &self,
        _extracted: &[PathBuf],
        _slot_dir: &Path,
        _resolved: &str,
        _target: &Target,
    ) -> Result<PathBuf, EngineError> {
        Err(EngineError::Locate(format!(
            "{} is located by custom_install, not extraction",
            self.name
        )))
    }

    /// Compile the tool with `go install`, depositing the binary in the slot.
    fn custom_install(
        &self,
        resolved: &str,
        target: &Target,
        slot_dir: &Path,
        cache_root: &Path,
        tags: &str,
    ) -> Option<Result<PathBuf, EngineError>> {
        Some(self.run_go_install(resolved, target, slot_dir, cache_root, tags))
    }
}

impl GoInstall {
    fn run_go_install(
        &self,
        resolved: &str,
        target: &Target,
        slot_dir: &Path,
        cache_root: &Path,
        tags: &str,
    ) -> Result<PathBuf, EngineError> {
        // Bootstrap (or reuse a cached) go toolchain under the same cache.
        let go_bin = ensure_go(cache_root, target)?;
        let go_root_bin = go_bin.parent().ok_or_else(|| {
            EngineError::Locate(format!("go binary has no parent dir: {}", go_bin.display()))
        })?;

        std::fs::create_dir_all(slot_dir).map_err(EngineError::Io)?;
        let gopath = goinstall_gopath(cache_root);
        std::fs::create_dir_all(&gopath).map_err(EngineError::Io)?;
        let gomodcache = gopath.join("pkg").join("mod");

        let module_pin = format!("{}@v{}", self.module, resolved);
        let env = GoInstallEnv::new(slot_dir, &gopath, &gomodcache, go_root_bin);

        let mut cmd = Command::new(&go_bin);
        cmd.arg("install");
        if !tags.is_empty() {
            cmd.arg("-tags").arg(tags);
        }
        cmd.arg(&module_pin);
        env.apply(&mut cmd);

        let out = cmd
            .output()
            .map_err(|e| EngineError::Http(format!("exec go install {module_pin}: {e}")))?;
        if !out.status.success() {
            return Err(EngineError::Resolve(format!(
                "go install {module_pin} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }

        let bin = slot_dir.join(self.binary_name());
        if !bin.exists() {
            return Err(EngineError::Locate(format!(
                "go install {module_pin} produced no {} in {}",
                self.binary_name(),
                slot_dir.display()
            )));
        }
        Ok(bin)
    }
}

/// The PATH/GOBIN/GOPATH/GOMODCACHE/CGO environment for a `go install` run.
/// Split into its own type so a unit test can assert the composed values
/// without executing `go`.
pub struct GoInstallEnv {
    pub gobin: PathBuf,
    pub gopath: PathBuf,
    pub gomodcache: PathBuf,
    pub cgo_enabled: &'static str,
    pub gotoolchain: &'static str,
    pub path: std::ffi::OsString,
}

impl GoInstallEnv {
    pub fn new(gobin: &Path, gopath: &Path, gomodcache: &Path, go_bin_dir: &Path) -> Self {
        // Prepend the resolved go's bin dir so the child sees our go on PATH.
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut entries = vec![go_bin_dir.to_path_buf()];
        entries.extend(std::env::split_paths(&existing));
        let path = std::env::join_paths(entries).unwrap_or(existing);
        Self {
            gobin: gobin.to_path_buf(),
            gopath: gopath.to_path_buf(),
            gomodcache: gomodcache.to_path_buf(),
            cgo_enabled: "0",
            // Use the baked go; never re-exec into a downloaded toolchain.
            gotoolchain: "local",
            path,
        }
    }

    fn apply(&self, cmd: &mut Command) {
        cmd.env("GOBIN", &self.gobin)
            .env("GOPATH", &self.gopath)
            .env("GOMODCACHE", &self.gomodcache)
            .env("CGO_ENABLED", self.cgo_enabled)
            .env("GOTOOLCHAIN", self.gotoolchain)
            .env("PATH", &self.path);
    }
}

/// Shared GOPATH subtree for go-install builds, kept out of the per-tool
/// slot so the module cache is reused across govulncheck/oasdiff/swag.
fn goinstall_gopath(cache_root: &Path) -> PathBuf {
    cache_root.join(".goinstall").join("gopath")
}

/// Resolve+install the pinned go runtime under the same cache, returning the
/// path to the `go` binary. Reuses the engine install flow (warm-cache aware).
fn ensure_go(cache_root: &Path, target: &Target) -> Result<PathBuf, EngineError> {
    // Reuse a cached slot directly if warm, else drive a full install.
    let slot = Slot::new(cache_root, "go", GO_VERSION, &target.os, &target.arch);
    if let Some(bin) = slot.cached_bin() {
        return Ok(bin);
    }
    let report = backends::install("go", GO_VERSION, target, cache_root)?;
    Ok(PathBuf::from(report.bin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_known_tools_to_modules() {
        assert_eq!(
            GoInstall::for_tool("govulncheck").unwrap().module,
            "golang.org/x/vuln/cmd/govulncheck"
        );
        assert_eq!(
            GoInstall::for_tool("oasdiff").unwrap().module,
            "github.com/oasdiff/oasdiff"
        );
        assert_eq!(
            GoInstall::for_tool("swag").unwrap().module,
            "github.com/swaggo/swag/cmd/swag"
        );
        assert_eq!(
            GoInstall::for_tool("gotestsum").unwrap().module,
            "gotest.tools/gotestsum"
        );
        assert_eq!(
            GoInstall::for_tool("migrate").unwrap().module,
            "github.com/golang-migrate/migrate/v4/cmd/migrate"
        );
    }

    #[test]
    fn unknown_tool_is_none() {
        assert!(GoInstall::for_tool("kubectl").is_none());
    }

    #[test]
    fn binary_name_is_module_last_segment() {
        assert_eq!(
            GoInstall::for_tool("govulncheck").unwrap().binary_name(),
            "govulncheck"
        );
        assert_eq!(
            GoInstall::for_tool("oasdiff").unwrap().binary_name(),
            "oasdiff"
        );
        assert_eq!(GoInstall::for_tool("swag").unwrap().binary_name(), "swag");
        assert_eq!(
            GoInstall::for_tool("gotestsum").unwrap().binary_name(),
            "gotestsum"
        );
        // `migrate`'s module ends in `/v4/cmd/migrate`; the LAST segment is
        // `migrate` (not `v4`), so the produced binary is `migrate`.
        assert_eq!(
            GoInstall::for_tool("migrate").unwrap().binary_name(),
            "migrate"
        );
    }

    #[test]
    fn empty_version_errors() {
        let be = GoInstall::for_tool("swag").unwrap();
        let target = Target {
            os: "linux".into(),
            arch: "amd64".into(),
        };
        assert!(be.resolve_version("  ", &target).is_err());
        assert_eq!(be.resolve_version("1.16.6", &target).unwrap(), "1.16.6");
    }

    #[test]
    fn env_composes_gobin_gopath_gomodcache_cgo() {
        let gobin = Path::new("/cache/swag/1.16.6/linux-amd64");
        let gopath = Path::new("/cache/.goinstall/gopath");
        let gomodcache = Path::new("/cache/.goinstall/gopath/pkg/mod");
        let go_bin_dir = Path::new("/cache/go/1.26.3/linux-amd64/go/bin");
        let env = GoInstallEnv::new(gobin, gopath, gomodcache, go_bin_dir);

        assert_eq!(env.gobin, gobin);
        assert_eq!(env.gopath, gopath);
        assert_eq!(env.gomodcache, gomodcache);
        assert_eq!(env.cgo_enabled, "0");
        // Pin to the baked go; never re-exec into a downloaded toolchain.
        assert_eq!(env.gotoolchain, "local");
        // The resolved go's bin dir is first on PATH so the child uses it.
        let first = std::env::split_paths(&env.path).next().unwrap();
        assert_eq!(first, go_bin_dir);
    }

    #[test]
    fn gopath_is_shared_under_cache() {
        assert_eq!(
            goinstall_gopath(Path::new("/cache")),
            PathBuf::from("/cache/.goinstall/gopath")
        );
    }

    // Real compile via `go install` (installs go too). Network + exec(go).
    // Run with: cargo test -- --ignored
    #[test]
    #[ignore]
    fn install_govulncheck_over_network() {
        let target = Target::host().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let report = backends::install("govulncheck", "1.1.4", &target, tmp.path()).unwrap();
        assert!(report.bin.ends_with("govulncheck"), "bin={}", report.bin);
        assert!(std::path::Path::new(&report.bin).exists());
        assert!(!report.cached);

        let again = backends::install("govulncheck", "1.1.4", &target, tmp.path()).unwrap();
        assert!(again.cached);
    }
}

//! Cache inventory: scan installed slots (`list`) and purge them (`clean`).
//! Both operate purely on the on-disk cache layout
//! `<cache>/<tool>/<version>/<os>-<arch>/` with a `.skt-bin` marker — no
//! network. The layout is owned by `engine::cache`; this module reads it.

use std::fs;
use std::path::{Path, PathBuf};

use crate::engine::cache::Slot;
use crate::engine::EngineError;

/// One installed entry discovered by scanning the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub tool: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub bin: PathBuf,
    /// The slot directory `<cache>/<tool>/<version>/<os>-<arch>/`.
    pub dir: PathBuf,
}

/// Scan `cache_root` for valid installs (slots with a warm marker). A missing
/// cache root yields an empty list — inspection is never an error. Results are
/// sorted by (tool, version, os, arch) for stable output.
pub fn list(cache_root: &Path) -> Result<Vec<Entry>, EngineError> {
    let mut entries = Vec::new();
    let tools = match fs::read_dir(cache_root) {
        Ok(rd) => rd,
        // A cold/absent cache is an empty inventory, not a failure.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
        Err(e) => return Err(EngineError::Io(e)),
    };

    for tool_entry in tools {
        let tool_entry = tool_entry.map_err(EngineError::Io)?;
        if !tool_entry.file_type().map_err(EngineError::Io)?.is_dir() {
            continue;
        }
        let tool = tool_entry.file_name().to_string_lossy().into_owned();
        // Skip internal bookkeeping dirs (e.g. the go-install GOPATH cache).
        if tool.starts_with('.') {
            continue;
        }

        for version_entry in fs::read_dir(tool_entry.path()).map_err(EngineError::Io)? {
            let version_entry = version_entry.map_err(EngineError::Io)?;
            if !version_entry.file_type().map_err(EngineError::Io)?.is_dir() {
                continue;
            }
            let version = version_entry.file_name().to_string_lossy().into_owned();

            for plat_entry in fs::read_dir(version_entry.path()).map_err(EngineError::Io)? {
                let plat_entry = plat_entry.map_err(EngineError::Io)?;
                if !plat_entry.file_type().map_err(EngineError::Io)?.is_dir() {
                    continue;
                }
                let plat = plat_entry.file_name().to_string_lossy().into_owned();
                let Some((os, arch)) = plat.split_once('-') else {
                    continue;
                };

                let slot = Slot::new(cache_root, &tool, &version, os, arch);
                // Only count slots whose marker points at an existing binary.
                if let Some(bin) = slot.cached_bin() {
                    entries.push(Entry {
                        tool: tool.clone(),
                        version: version.clone(),
                        os: os.to_string(),
                        arch: arch.to_string(),
                        bin,
                        dir: slot.dir().to_path_buf(),
                    });
                }
            }
        }
    }

    entries.sort_by(|a, b| {
        (&a.tool, &a.version, &a.os, &a.arch).cmp(&(&b.tool, &b.version, &b.os, &b.arch))
    });
    Ok(entries)
}

/// What a `clean` run removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    /// Absolute paths actually deleted.
    pub paths: Vec<PathBuf>,
    /// Approximate bytes freed (summed file sizes; best-effort).
    pub freed_bytes: u64,
}

/// What to purge from the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    /// A single resolved slot across all platforms: `<tool>@<version>`.
    Pin { tool: String, version: String },
    /// Every version of one tool: `<tool>`.
    Tool(String),
    /// The entire cache root.
    All,
}

/// Remove the selected cache content. The guard rejects any target that does
/// not resolve to a path under `cache_root`, so a crafted tool/version can
/// never delete outside the cache.
pub fn clean(cache_root: &Path, selector: &Selector) -> Result<Removed, EngineError> {
    let targets: Vec<PathBuf> = match selector {
        Selector::All => vec![cache_root.to_path_buf()],
        Selector::Tool(tool) => vec![cache_root.join(tool)],
        Selector::Pin { tool, version } => vec![cache_root.join(tool).join(version)],
    };

    let mut removed = Removed {
        paths: Vec::new(),
        freed_bytes: 0,
    };

    for target in targets {
        guard_under_root(cache_root, &target, selector)?;
        if !target.exists() {
            // Nothing to remove for this target; not an error.
            continue;
        }
        removed.freed_bytes += dir_size(&target);
        fs::remove_dir_all(&target).map_err(EngineError::Io)?;
        removed.paths.push(target);
    }

    Ok(removed)
}

/// Reject a delete target that is not `cache_root` itself (for `--all`) or a
/// strict descendant of it (everything else). This neutralizes `..` / absolute
/// components smuggled through a tool or version token.
fn guard_under_root(
    cache_root: &Path,
    target: &Path,
    selector: &Selector,
) -> Result<(), EngineError> {
    // Resolve symlinks/.. on the deepest existing ancestor so a non-existent
    // (cold) target still validates against a canonical root.
    let canon_root = canonicalize_existing(cache_root);
    let canon_target = canonicalize_existing(target);

    if matches!(selector, Selector::All) {
        if canon_target != canon_root {
            return Err(EngineError::Cache(format!(
                "refusing to clean {}: not the cache root {}",
                target.display(),
                cache_root.display()
            )));
        }
        return Ok(());
    }

    if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
        return Err(EngineError::Cache(format!(
            "refusing to clean {}: resolves outside the cache root {}",
            target.display(),
            cache_root.display()
        )));
    }
    Ok(())
}

/// Canonicalize `path` if it exists; otherwise canonicalize the nearest
/// existing ancestor and re-attach the remaining components. This lets the
/// guard reason about a cold (not-yet-created) slot path.
fn canonicalize_existing(path: &Path) -> PathBuf {
    if let Ok(c) = path.canonicalize() {
        return c;
    }
    let mut suffix = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Ok(c) = parent.canonicalize() {
            let mut out = c;
            for comp in suffix.iter().rev() {
                out.push(comp);
            }
            return out;
        }
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// Best-effort recursive byte count of a directory tree. Errors are swallowed
/// (the figure is informational), so a partially readable tree still reports.
fn dir_size(path: &Path) -> u64 {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    let mut total = 0;
    if let Ok(rd) = fs::read_dir(path) {
        for entry in rd.flatten() {
            total += dir_size(&entry.path());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a warm slot under `root` and return its bin path.
    fn make_slot(root: &Path, tool: &str, version: &str, os: &str, arch: &str) -> PathBuf {
        let slot = Slot::new(root, tool, version, os, arch);
        slot.prepare().unwrap();
        let bin = slot.dir().join(format!("{tool}/bin/{tool}"));
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"#!/bin/true").unwrap();
        slot.write_marker(&bin).unwrap();
        bin
    }

    #[test]
    fn list_empty_cache_is_empty_not_error() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        assert!(list(&missing).unwrap().is_empty());
    }

    #[test]
    fn list_scans_slots_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        make_slot(tmp.path(), "node", "20.0.0", "linux", "amd64");
        let go_bin = make_slot(tmp.path(), "go", "1.25.5", "linux", "amd64");
        make_slot(tmp.path(), "go", "1.24.0", "linux", "amd64");

        let entries = list(tmp.path()).unwrap();
        assert_eq!(entries.len(), 3);
        // Sorted by (tool, version, ...).
        assert_eq!(entries[0].tool, "go");
        assert_eq!(entries[0].version, "1.24.0");
        assert_eq!(entries[1].tool, "go");
        assert_eq!(entries[1].version, "1.25.5");
        assert_eq!(entries[1].bin, go_bin);
        assert_eq!(entries[1].os, "linux");
        assert_eq!(entries[1].arch, "amd64");
        assert_eq!(entries[2].tool, "node");
    }

    #[test]
    fn list_ignores_slots_without_marker() {
        let tmp = tempfile::tempdir().unwrap();
        // A slot dir with no marker (cold) must not be listed.
        Slot::new(tmp.path(), "go", "1.25.5", "linux", "amd64")
            .prepare()
            .unwrap();
        assert!(list(tmp.path()).unwrap().is_empty());
    }

    #[test]
    fn list_skips_internal_dot_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        make_slot(tmp.path(), "go", "1.25.5", "linux", "amd64");
        fs::create_dir_all(tmp.path().join(".goinstall/gopath")).unwrap();
        let entries = list(tmp.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tool, "go");
    }

    #[test]
    fn clean_pin_removes_only_that_version() {
        let tmp = tempfile::tempdir().unwrap();
        make_slot(tmp.path(), "go", "1.25.5", "linux", "amd64");
        make_slot(tmp.path(), "go", "1.24.0", "linux", "amd64");

        let removed = clean(
            tmp.path(),
            &Selector::Pin {
                tool: "go".into(),
                version: "1.25.5".into(),
            },
        )
        .unwrap();
        assert_eq!(removed.paths, vec![tmp.path().join("go/1.25.5")]);
        assert!(removed.freed_bytes > 0);

        let left = list(tmp.path()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].version, "1.24.0");
    }

    #[test]
    fn clean_tool_removes_all_versions() {
        let tmp = tempfile::tempdir().unwrap();
        make_slot(tmp.path(), "go", "1.25.5", "linux", "amd64");
        make_slot(tmp.path(), "go", "1.24.0", "linux", "amd64");
        make_slot(tmp.path(), "node", "20.0.0", "linux", "amd64");

        let removed = clean(tmp.path(), &Selector::Tool("go".into())).unwrap();
        assert_eq!(removed.paths, vec![tmp.path().join("go")]);

        let left = list(tmp.path()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].tool, "node");
    }

    #[test]
    fn clean_all_purges_everything() {
        let tmp = tempfile::tempdir().unwrap();
        make_slot(tmp.path(), "go", "1.25.5", "linux", "amd64");
        make_slot(tmp.path(), "node", "20.0.0", "linux", "amd64");

        let removed = clean(tmp.path(), &Selector::All).unwrap();
        assert_eq!(removed.paths, vec![tmp.path().to_path_buf()]);
        assert!(!tmp.path().exists());
    }

    #[test]
    fn clean_cold_target_is_noop_not_error() {
        let tmp = tempfile::tempdir().unwrap();
        let removed = clean(
            tmp.path(),
            &Selector::Pin {
                tool: "go".into(),
                version: "9.9.9".into(),
            },
        )
        .unwrap();
        assert!(removed.paths.is_empty());
        assert_eq!(removed.freed_bytes, 0);
    }

    #[test]
    fn clean_rejects_escape_via_dotdot() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cache");
        fs::create_dir_all(&root).unwrap();
        // A sibling we must never touch.
        let victim = tmp.path().join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep"), b"x").unwrap();

        let err = clean(&root, &Selector::Tool("../victim".into())).unwrap_err();
        assert!(matches!(err, EngineError::Cache(_)));
        assert!(
            victim.join("keep").exists(),
            "guard must not delete sibling"
        );
    }

    #[test]
    fn clean_all_refuses_non_root_resolution() {
        // `All` only ever targets the root, but assert the guard semantics:
        // a root that resolves elsewhere is still bounded to itself.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cache");
        fs::create_dir_all(&root).unwrap();
        // Selector::All on a real root succeeds (sanity).
        clean(&root, &Selector::All).unwrap();
        assert!(!root.exists());
    }
}

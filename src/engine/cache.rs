//! Content cache. Layout: <cache>/<tool>/<resolved>/<os>-<arch>/, with a
//! `.skt-bin` marker recording the binary path for a network-free warm hit.
//! Cache key is always the RESOLVED version.

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::engine::EngineError;

const MARKER: &str = ".skt-bin";

/// One cache slot for a (tool, resolved-version, os, arch) tuple.
#[derive(Debug, Clone)]
pub struct Slot {
    dir: PathBuf,
}

impl Slot {
    /// Build the slot path under `root`. Does not touch the filesystem.
    pub fn new(root: &Path, tool: &str, resolved: &str, os: &str, arch: &str) -> Self {
        let dir = root.join(tool).join(resolved).join(format!("{os}-{arch}"));
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn marker_path(&self) -> PathBuf {
        self.dir.join(MARKER)
    }

    /// Read the cached binary path if this slot is warm (marker present and
    /// the recorded binary still exists). Returns None on a cold slot.
    ///
    /// The marker must name a FILE: a pre-#1034 locate_exe could record a
    /// directory (zig 0.16.0 ships lib/std/zig/), and an `exists()` check
    /// keeps such a slot warm forever, so the corrected locate_exe never runs
    /// and upgrading skt cannot repair the cache on its own.
    pub fn cached_bin(&self) -> Option<PathBuf> {
        let marker = self.marker_path();
        let content = fs::read_to_string(&marker).ok()?;
        let bin = PathBuf::from(content.trim());
        if bin.is_file() {
            Some(bin)
        } else {
            None
        }
    }

    /// Ensure the slot directory exists for extraction.
    pub fn prepare(&self) -> Result<(), EngineError> {
        fs::create_dir_all(&self.dir).map_err(EngineError::Io)
    }

    /// Write the marker recording `bin` as the resolved binary path.
    pub fn write_marker(&self, bin: &Path) -> Result<(), EngineError> {
        fs::write(self.marker_path(), bin.to_string_lossy().as_bytes()).map_err(EngineError::Io)
    }

    /// Take the slot's install lock, blocking while another skt process
    /// installs the same slot. The kernel drops it if the holder dies.
    pub fn lock(&self) -> Result<LockedSlot<'_>, EngineError> {
        let parent = self.parent()?;
        fs::create_dir_all(parent).map_err(EngineError::Io)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(parent.join(format!(".{}.lock", self.platform())))
            .map_err(EngineError::Io)?;
        file.lock().map_err(EngineError::Io)?;
        Ok(LockedSlot {
            slot: self,
            _lock: file,
        })
    }

    fn parent(&self) -> Result<&Path, EngineError> {
        self.dir.parent().ok_or_else(|| {
            EngineError::Cache(format!("slot has no parent: {}", self.dir.display()))
        })
    }

    fn platform(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn staging_prefix(&self) -> String {
        format!(".{}.staging-", self.platform())
    }
}

/// A slot whose install lock this process holds. Installs go through it so
/// the final directory only ever appears complete: the tree is built in a
/// staging directory next to it and renamed into place.
pub struct LockedSlot<'a> {
    slot: &'a Slot,
    _lock: fs::File,
}

impl LockedSlot<'_> {
    pub fn cached_bin(&self) -> Option<PathBuf> {
        self.slot.cached_bin()
    }

    /// A fresh, empty staging directory, removed on drop unless committed.
    /// Clears what an interrupted install left behind first: its staging
    /// directories, and a slot directory with no valid marker.
    pub fn stage(&self) -> Result<TempDir, EngineError> {
        let parent = self.slot.parent()?;
        let prefix = self.slot.staging_prefix();
        for entry in fs::read_dir(parent).map_err(EngineError::Io)? {
            let entry = entry.map_err(EngineError::Io)?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                fs::remove_dir_all(entry.path()).map_err(EngineError::Io)?;
            }
        }
        if self.slot.cached_bin().is_none() && self.slot.dir.symlink_metadata().is_ok() {
            fs::remove_dir_all(&self.slot.dir).map_err(EngineError::Io)?;
        }
        tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir_in(parent)
            .map_err(EngineError::Io)
    }

    /// Move a staged install into the slot. `bin` is the binary's path inside
    /// `staging`; the returned path is the same binary inside the slot.
    pub fn commit(&self, staging: TempDir, bin: &Path) -> Result<PathBuf, EngineError> {
        let rel = bin.strip_prefix(staging.path()).map_err(|_| {
            EngineError::Locate(format!(
                "{} is outside the install directory {}",
                bin.display(),
                staging.path().display()
            ))
        })?;
        if !bin.is_file() {
            return Err(EngineError::Locate(format!(
                "{} is not a file",
                bin.display()
            )));
        }
        let final_bin = self.slot.dir.join(rel);
        fs::write(
            staging.path().join(MARKER),
            final_bin.to_string_lossy().as_bytes(),
        )
        .map_err(EngineError::Io)?;
        fs::rename(staging.path(), &self.slot.dir).map_err(EngineError::Io)?;
        let _ = staging.keep();
        Ok(final_bin)
    }
}

/// Default cache root: $XDG_CACHE_HOME/skt, else ~/.cache/skt.
pub fn default_cache_dir() -> Result<PathBuf, EngineError> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("skt"));
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or_else(|| EngineError::Cache("HOME is not set".into()))?;
    Ok(PathBuf::from(home).join(".cache").join("skt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_layout_is_tool_version_osarch() {
        let slot = Slot::new(Path::new("/cache"), "go", "1.25.5", "linux", "amd64");
        assert_eq!(slot.dir(), Path::new("/cache/go/1.25.5/linux-amd64"));
    }

    #[test]
    fn marker_roundtrip_warm_hit() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = Slot::new(tmp.path(), "go", "1.25.5", "linux", "amd64");
        slot.prepare().unwrap();
        // No marker yet -> cold.
        assert!(slot.cached_bin().is_none());

        let bin = slot.dir().join("go/bin/go");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"#!/bin/true").unwrap();
        slot.write_marker(&bin).unwrap();

        assert_eq!(slot.cached_bin(), Some(bin));
    }

    #[test]
    fn marker_without_binary_is_cold() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = Slot::new(tmp.path(), "go", "1.25.5", "linux", "amd64");
        slot.prepare().unwrap();
        slot.write_marker(Path::new("/does/not/exist/go")).unwrap();
        assert!(slot.cached_bin().is_none());
    }

    #[test]
    fn marker_pointing_at_directory_is_cold() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = Slot::new(tmp.path(), "zig", "0.16.0", "linux", "amd64");
        slot.prepare().unwrap();
        // zig 0.16.0 ships lib/std/zig/ next to the real binary; a marker
        // recording that directory must not count as a warm slot.
        let dir = slot.dir().join("zig-x86_64-linux-0.16.0/lib/std/zig");
        fs::create_dir_all(&dir).unwrap();
        slot.write_marker(&dir).unwrap();
        assert!(slot.cached_bin().is_none());
    }

    #[test]
    fn xdg_cache_home_wins() {
        let prev = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", "/tmp/xdg");
        assert_eq!(default_cache_dir().unwrap(), PathBuf::from("/tmp/xdg/skt"));
        match prev {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }
    }
}

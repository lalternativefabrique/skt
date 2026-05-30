//! Stable, versioned JSON output contract.

use std::path::Path;

use serde::Serialize;

/// The install/where result printed as JSON on stdout. Field names are a
/// stable contract consumed by sklp — do not rename without versioning.
#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub tool: String,
    pub requested: String,
    pub resolved: String,
    pub bin_dir: String,
    pub bin: String,
    pub cached: bool,
}

impl InstallReport {
    pub fn new(tool: &str, requested: &str, resolved: &str, bin: &Path, cached: bool) -> Self {
        let bin_dir = bin
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            tool: tool.to_string(),
            requested: requested.to_string(),
            resolved: resolved.to_string(),
            bin_dir,
            bin: bin.to_string_lossy().into_owned(),
            cached,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("InstallReport serializes")
    }
}

/// The resolve-only result: tool + the version we resolved the pin to.
#[derive(Debug, Clone, Serialize)]
pub struct ResolveReport {
    pub tool: String,
    pub requested: String,
    pub resolved: String,
}

impl ResolveReport {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("ResolveReport serializes")
    }
}

/// One installed entry in the `list` JSON output.
#[derive(Debug, Clone, Serialize)]
pub struct ListEntry {
    pub tool: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub bin: String,
}

impl ListEntry {
    pub fn from_inventory(e: &crate::engine::inventory::Entry) -> Self {
        Self {
            tool: e.tool.clone(),
            version: e.version.clone(),
            os: e.os.clone(),
            arch: e.arch.clone(),
            bin: e.bin.to_string_lossy().into_owned(),
        }
    }
}

/// The `clean` result: the paths removed plus an approximate freed-byte count.
#[derive(Debug, Clone, Serialize)]
pub struct CleanReport {
    pub removed: Vec<String>,
    pub freed_bytes: u64,
}

impl CleanReport {
    pub fn from_removed(r: &crate::engine::inventory::Removed) -> Self {
        Self {
            removed: r
                .paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            freed_bytes: r.freed_bytes,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("CleanReport serializes")
    }
}

/// Serialize a list of entries as a JSON array.
pub fn list_to_json(entries: &[ListEntry]) -> String {
    serde_json::to_string(entries).expect("ListEntry array serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_report_derives_bin_dir() {
        let r = InstallReport::new(
            "go",
            "1.25.5",
            "1.25.5",
            Path::new("/cache/go/1.25.5/linux-amd64/go/bin/go"),
            false,
        );
        assert_eq!(r.bin_dir, "/cache/go/1.25.5/linux-amd64/go/bin");
        let json: serde_json::Value = serde_json::from_str(&r.to_json()).unwrap();
        assert_eq!(json["tool"], "go");
        assert_eq!(json["cached"], false);
        assert_eq!(json["bin"], "/cache/go/1.25.5/linux-amd64/go/bin/go");
    }
}

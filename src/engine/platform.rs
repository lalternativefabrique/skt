//! Host OS/arch detection and normalization to vendor tokens.

use crate::engine::EngineError;

/// Host target: an OS token plus an arch token, both already normalized
/// to the convention a backend expects (backends remap further if needed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub os: String,
    pub arch: String,
}

impl Target {
    /// Detect the host target from the running binary.
    pub fn host() -> Result<Self, EngineError> {
        Ok(Self {
            os: normalize_os(std::env::consts::OS)?,
            arch: normalize_arch(std::env::consts::ARCH)?,
        })
    }
}

/// Map Rust `std::env::consts::OS` to the common lowercase OS token.
/// linux/darwin/windows pass through; everything else is unsupported.
pub fn normalize_os(os: &str) -> Result<String, EngineError> {
    match os {
        "linux" | "macos" | "windows" => Ok(canonical_os(os).to_string()),
        other => Err(EngineError::UnsupportedPlatform(format!("os {other}"))),
    }
}

fn canonical_os(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        other => other,
    }
}

/// Map Rust `std::env::consts::ARCH` to the GOARCH-style token most
/// vendors (including Go) use: x86_64 → amd64, aarch64 → arm64.
pub fn normalize_arch(arch: &str) -> Result<String, EngineError> {
    match arch {
        "x86_64" => Ok("amd64".to_string()),
        "aarch64" => Ok("arm64".to_string()),
        other => Err(EngineError::UnsupportedPlatform(format!("arch {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arch_x86_64_maps_to_amd64() {
        assert_eq!(normalize_arch("x86_64").unwrap(), "amd64");
    }

    #[test]
    fn arch_aarch64_maps_to_arm64() {
        assert_eq!(normalize_arch("aarch64").unwrap(), "arm64");
    }

    #[test]
    fn unknown_arch_errors() {
        assert!(normalize_arch("riscv64").is_err());
    }

    #[test]
    fn os_macos_maps_to_darwin() {
        assert_eq!(normalize_os("macos").unwrap(), "darwin");
    }

    #[test]
    fn os_linux_passes_through() {
        assert_eq!(normalize_os("linux").unwrap(), "linux");
    }

    #[test]
    fn unknown_os_errors() {
        assert!(normalize_os("plan9").is_err());
    }
}

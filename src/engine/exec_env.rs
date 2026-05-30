//! Child-process environment for `skt exec`: prepend a tool's bin dir to PATH
//! so the spawned command resolves the skt-managed binary first. Split out so
//! a unit test can assert the composed PATH without spawning a process (mirrors
//! `GoInstallEnv`).

use std::ffi::OsString;
use std::path::Path;

/// The composed PATH placing `bin_dir` ahead of the inherited entries.
pub struct ExecEnv {
    pub path: OsString,
}

impl ExecEnv {
    /// Build the child PATH from the current process PATH with `bin_dir`
    /// prepended. Reads `std::env::var_os("PATH")`.
    pub fn new(bin_dir: &Path) -> Self {
        Self::from_path(bin_dir, std::env::var_os("PATH").as_deref())
    }

    /// Pure composition over an explicit existing PATH, for testing.
    pub fn from_path(bin_dir: &Path, existing: Option<&std::ffi::OsStr>) -> Self {
        let existing = existing.map(OsString::from).unwrap_or_default();
        let mut entries = vec![bin_dir.to_path_buf()];
        // Skip empty PATH segments: on Unix an empty entry means "current
        // directory" (a footgun) and an absent/empty inherited PATH would
        // otherwise leave a dangling separator.
        entries.extend(std::env::split_paths(&existing).filter(|p| !p.as_os_str().is_empty()));
        let path = std::env::join_paths(entries).unwrap_or(existing);
        Self { path }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn prepends_bin_dir_to_existing_path() {
        let bin_dir = Path::new("/cache/go/1.25.5/linux-amd64/go/bin");
        let existing = OsString::from("/usr/bin:/bin");
        let env = ExecEnv::from_path(bin_dir, Some(existing.as_os_str()));

        let entries: Vec<PathBuf> = std::env::split_paths(&env.path).collect();
        assert_eq!(entries[0], bin_dir);
        assert_eq!(entries[1], PathBuf::from("/usr/bin"));
        assert_eq!(entries[2], PathBuf::from("/bin"));
    }

    #[test]
    fn empty_existing_path_yields_just_bin_dir() {
        let bin_dir = Path::new("/cache/go/bin");
        let env = ExecEnv::from_path(bin_dir, None);
        let entries: Vec<PathBuf> = std::env::split_paths(&env.path).collect();
        assert_eq!(entries, vec![bin_dir.to_path_buf()]);
    }
}

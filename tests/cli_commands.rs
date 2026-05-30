//! Integration coverage for the hand-use CLI commands: bin, list, clean, exec.
//! Network-free cases drive the engine inventory + exec env directly on a
//! fabricated tmpdir cache. Real install/exec cases hit the wire / spawn a
//! child and are gated behind `#[ignore]`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use skt::engine::cache::Slot;
use skt::engine::exec_env::ExecEnv;
use skt::engine::inventory::{self, Selector};

/// Fabricate a warm slot (dir + binary + marker) and return the bin path.
fn warm_slot(root: &Path, tool: &str, version: &str, os: &str, arch: &str) -> PathBuf {
    let slot = Slot::new(root, tool, version, os, arch);
    slot.prepare().unwrap();
    let bin = slot.dir().join(format!("{tool}/bin/{tool}"));
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::write(&bin, b"#!/bin/true").unwrap();
    slot.write_marker(&bin).unwrap();
    bin
}

#[test]
fn list_parses_tool_version_arch_from_layout() {
    let tmp = tempfile::tempdir().unwrap();
    warm_slot(tmp.path(), "go", "1.25.5", "linux", "amd64");
    warm_slot(tmp.path(), "node", "20.0.0", "darwin", "arm64");

    let entries = inventory::list(tmp.path()).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].tool, "go");
    assert_eq!(entries[0].version, "1.25.5");
    assert_eq!(entries[0].os, "linux");
    assert_eq!(entries[0].arch, "amd64");
    assert_eq!(entries[1].tool, "node");
    assert_eq!(entries[1].arch, "arm64");
}

#[test]
fn list_empty_cache_is_empty() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(inventory::list(tmp.path()).unwrap().is_empty());
}

#[test]
fn clean_pin_then_list_reflects_removal() {
    let tmp = tempfile::tempdir().unwrap();
    warm_slot(tmp.path(), "go", "1.25.5", "linux", "amd64");
    warm_slot(tmp.path(), "go", "1.24.0", "linux", "amd64");

    inventory::clean(
        tmp.path(),
        &Selector::Pin {
            tool: "go".into(),
            version: "1.25.5".into(),
        },
    )
    .unwrap();

    let left = inventory::list(tmp.path()).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].version, "1.24.0");
}

#[test]
fn clean_guard_rejects_escape() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cache");
    fs::create_dir_all(&root).unwrap();
    let victim = tmp.path().join("victim");
    fs::create_dir_all(&victim).unwrap();

    let err = inventory::clean(&root, &Selector::Tool("../victim".into())).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("refusing"), "unexpected: {msg}");
    assert!(victim.exists(), "guard must not delete outside cache root");
}

#[test]
fn exec_env_prepends_bin_dir() {
    let bin_dir = Path::new("/cache/go/1.25.5/linux-amd64/go/bin");
    let env = ExecEnv::from_path(bin_dir, Some(std::ffi::OsStr::new("/usr/bin:/bin")));
    let first = std::env::split_paths(&env.path).next().unwrap();
    assert_eq!(first, bin_dir);
}

// --- Real install / spawn coverage (network or child process). ---

/// Build the `skt` binary once and return its path.
fn skt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_skt"))
}

#[test]
#[ignore]
fn bin_prints_only_the_path() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(skt_bin())
        .args(["bin", "go@1.25.5", "--cache-dir"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "skt bin failed: {out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    // Exactly one line, an absolute path to a `go` binary.
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected a single path line, got {lines:?}");
    let path = Path::new(lines[0].trim());
    assert!(path.is_absolute());
    assert!(path.exists());
    assert_eq!(path.file_name().unwrap(), "go");
}

#[test]
#[ignore]
fn exec_propagates_exit_code() {
    let tmp = tempfile::tempdir().unwrap();
    // `go` returns 2 on an unknown subcommand; assert skt mirrors it.
    let status = Command::new(skt_bin())
        .args(["exec", "go@1.25.5", "--cache-dir"])
        .arg(tmp.path())
        .args(["--", "go", "definitely-not-a-subcommand"])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
#[ignore]
fn exec_runs_with_tool_on_path() {
    let tmp = tempfile::tempdir().unwrap();
    // Assert the skt-managed bin dir is the PATH head inside the child.
    // We don't parse `go version`: Go's GOTOOLCHAIN=auto can re-exec a
    // different toolchain, so the version string is host-dependent. What
    // skt owns is the PATH wiring, so check `command -v go` resolves into
    // the cache slot for the requested pin.
    let out = Command::new(skt_bin())
        .args(["exec", "go@1.25.5", "--cache-dir"])
        .arg(tmp.path())
        .args(["--", "sh", "-c", "command -v go"])
        .output()
        .unwrap();
    assert!(out.status.success(), "exec failed: {out:?}");
    let resolved = String::from_utf8(out.stdout).unwrap();
    let resolved = PathBuf::from(resolved.trim());
    assert!(
        resolved.starts_with(tmp.path()),
        "go resolved outside the skt cache: {}",
        resolved.display()
    );
    assert!(
        resolved.ends_with("go/bin/go"),
        "unexpected resolved go path: {}",
        resolved.display()
    );
}

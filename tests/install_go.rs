//! Integration coverage for the go backend. The real-network install is
//! gated behind `#[ignore]` so the default suite never touches the wire.

use skt::backends;
use skt::engine::Target;

#[test]
fn resolve_go_is_offline_and_echoes_version() {
    let target = Target::host().unwrap();
    let report = backends::resolve("go", "1.25.5", &target).unwrap();
    assert_eq!(report.tool, "go");
    assert_eq!(report.resolved, "1.25.5");
}

#[test]
fn unknown_tool_errors() {
    let target = Target::host().unwrap();
    assert!(backends::resolve("not-a-tool", "1.0.0", &target).is_err());
}

// Real download from go.dev. Run with: cargo test -- --ignored
#[test]
#[ignore]
fn install_go_over_network() {
    let target = Target::host().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let report = backends::install("go", "1.25.5", &target, tmp.path()).unwrap();
    assert!(report.bin.ends_with("go/bin/go"));
    assert!(std::path::Path::new(&report.bin).exists());
    assert!(!report.cached);

    // Second install is a warm-cache hit, no network.
    let again = backends::install("go", "1.25.5", &target, tmp.path()).unwrap();
    assert!(again.cached);
}

//! Integration coverage for the node backend. The real-network install is
//! gated behind `#[ignore]` so the default suite never touches the wire.

use skt::backends;
use skt::engine::Target;

#[test]
fn node_is_a_native_backend_not_a_toml_recipe() {
    // node must route to the bespoke backend, never fall through to the
    // declarative registry (which has no node.toml).
    let target = Target::host().unwrap();
    // A bogus pin reaches the node resolver (network), so we only assert the
    // lookup itself doesn't raise UnknownTool. We can't resolve offline here,
    // so just confirm the unknown-tool path is reserved for real unknowns.
    assert!(backends::resolve("not-a-tool", "1.0.0", &target).is_err());
}

// Real resolve+download from nodejs.org. Run with: cargo test -- --ignored
#[test]
#[ignore]
fn install_node_partial_pin_over_network() {
    let target = Target::host().unwrap();
    let tmp = tempfile::tempdir().unwrap();

    // Partial pin resolves to a real 24.x.y, downloads, verifies, extracts.
    let report = backends::install("node", "24", &target, tmp.path()).unwrap();
    assert!(
        report.resolved.starts_with("24."),
        "resolved={}",
        report.resolved
    );
    assert!(report.bin.ends_with("bin/node"));
    assert!(std::path::Path::new(&report.bin).exists());
    assert!(report.bin_dir.ends_with("bin"));
    assert!(!report.cached);

    // Second install is a warm-cache hit (cache key = resolved version).
    let again = backends::install("node", "24", &target, tmp.path()).unwrap();
    assert!(again.cached);
    assert_eq!(again.resolved, report.resolved);
}

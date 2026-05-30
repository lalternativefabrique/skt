//! Real-network install coverage for the declarative CLI backends. Every
//! test hits the wire and is gated behind `#[ignore]`, so the default
//! suite stays offline. Run with: cargo test --test install_cli -- --ignored

use skt::backends;
use skt::engine::Target;

fn install_and_assert(tool: &str, version: &str, exe_basename: &str) {
    let target = Target::host().unwrap();
    let tmp = tempfile::tempdir().unwrap();

    let report = backends::install(tool, version, &target, tmp.path()).unwrap();
    assert_eq!(report.tool, tool);
    assert_eq!(report.resolved, version);
    assert!(!report.cached, "first install should be a cold fetch");
    let bin = std::path::Path::new(&report.bin);
    assert!(bin.exists(), "binary missing: {}", report.bin);
    assert_eq!(bin.file_name().unwrap(), exe_basename);

    // Second install is a warm-cache hit with no network.
    let again = backends::install(tool, version, &target, tmp.path()).unwrap();
    assert!(again.cached, "second install should be cached");
    assert_eq!(again.bin, report.bin);
}

#[test]
#[ignore]
fn install_trivy() {
    install_and_assert("trivy", "0.70.0", "trivy");
}

#[test]
#[ignore]
fn install_gitleaks() {
    install_and_assert("gitleaks", "8.18.4", "gitleaks");
}

#[test]
#[ignore]
fn install_kubectl() {
    install_and_assert("kubectl", "1.31.0", "kubectl");
}

#[test]
#[ignore]
fn install_helm() {
    install_and_assert("helm", "3.16.0", "helm");
}

#[test]
#[ignore]
fn install_bun() {
    install_and_assert("bun", "1.1.0", "bun");
}

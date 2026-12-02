//! Registry resolution order and embedded-recipe sanity, all offline.

use std::fs;
use std::sync::{Mutex, MutexGuard};

use skt::backends::toml_backend::Recipe;

/// Every test here resolves through `$SKT_REGISTRY_DIR`, which two of them
/// set: the process env is shared by the test threads.
static REGISTRY_ENV: Mutex<()> = Mutex::new(());

fn registry_env() -> MutexGuard<'static, ()> {
    REGISTRY_ENV.lock().unwrap_or_else(|e| e.into_inner())
}

/// Each shipped recipe must parse and expose at least the linux platform.
#[test]
fn embedded_recipes_parse() {
    let _env = registry_env();
    for name in [
        "trivy",
        "gitleaks",
        "kubectl",
        "helm",
        "bun",
        "golangci-lint",
        "air",
        "opentofu",
        "dive",
        "task",
        "just",
    ] {
        let recipe =
            Recipe::resolve(name).unwrap_or_else(|e| panic!("resolve embedded {name}: {e}"));
        assert_eq!(recipe.name, name);
        assert_eq!(recipe.kind, "cli");
        assert!(
            recipe.platform.contains_key("linux"),
            "{name} has no [platform.linux]"
        );
    }
}

/// An external override dir wins over the embedded set.
#[test]
fn external_override_wins_over_embedded() {
    let _env = registry_env();
    let tmp = tempfile::tempdir().unwrap();
    // Shadow the embedded `trivy` recipe with a marker name we can detect.
    fs::write(
        tmp.path().join("trivy.toml"),
        r#"
name = "trivy-override"
type = "cli"
[platform.linux]
download-file = "x"
checksum-file = "x"
exe-path = "x"
[install]
download-url = "https://example/x"
checksum-url = "https://example/x"
"#,
    )
    .unwrap();

    let prev = std::env::var_os("SKT_REGISTRY_DIR");
    std::env::set_var("SKT_REGISTRY_DIR", tmp.path());
    let recipe = Recipe::resolve("trivy").unwrap();
    match prev {
        Some(v) => std::env::set_var("SKT_REGISTRY_DIR", v),
        None => std::env::remove_var("SKT_REGISTRY_DIR"),
    }

    assert_eq!(recipe.name, "trivy-override");
}

/// A tool with no recipe yields an actionable error naming both sources.
#[test]
fn unknown_tool_has_actionable_error() {
    let _env = registry_env();
    let tmp = tempfile::tempdir().unwrap();
    let prev = std::env::var_os("SKT_REGISTRY_DIR");
    std::env::set_var("SKT_REGISTRY_DIR", tmp.path());
    let err = Recipe::resolve("does-not-exist").unwrap_err();
    match prev {
        Some(v) => std::env::set_var("SKT_REGISTRY_DIR", v),
        None => std::env::remove_var("SKT_REGISTRY_DIR"),
    }

    let msg = err.to_string();
    assert!(msg.contains("does-not-exist"), "msg: {msg}");
    assert!(msg.contains("embedded registry"), "msg: {msg}");
    assert!(msg.contains("write a does-not-exist.toml"), "msg: {msg}");
}

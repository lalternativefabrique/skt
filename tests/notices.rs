//! THIRD_PARTY_NOTICES must list every crate linked into the published binary.
//! Refresh it with `UPDATE_NOTICES=1 cargo test --test notices`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

const RELEASE_TARGET: &str = "x86_64-unknown-linux-gnu";
const RULE: &str =
    "================================================================================";

const PREAMBLE: &str = "THIRD-PARTY NOTICES

The skt binary contains the software listed below. Each component stays under
its own license.

skt includes code from XZ Utils <https://tukaani.org/xz/>: liblzma, which is in
the public domain, built from the sources in the lzma-sys crate.
";

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    license: Option<String>,
    manifest_path: PathBuf,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
}

#[derive(Deserialize)]
struct Resolve {
    root: String,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    deps: Vec<Dep>,
}

#[derive(Deserialize)]
struct Dep {
    pkg: String,
    dep_kinds: Vec<DepKind>,
}

#[derive(Deserialize)]
struct DepKind {
    kind: Option<String>,
}

impl Package {
    fn is_proc_macro(&self) -> bool {
        self.targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "proc-macro"))
    }

    fn label(&self) -> String {
        format!("{} {}", self.name, self.version)
    }
}

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn metadata() -> Metadata {
    let out = Command::new(env!("CARGO"))
        .args(["metadata", "--locked", "--format-version", "1"])
        .args(["--filter-platform", RELEASE_TARGET])
        .current_dir(repo())
        .output()
        .expect("run cargo metadata");
    assert!(
        out.status.success(),
        "cargo metadata: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("parse cargo metadata")
}

fn linked_crates(meta: &Metadata) -> Vec<&Package> {
    let packages: HashMap<&str, &Package> =
        meta.packages.iter().map(|p| (p.id.as_str(), p)).collect();
    let nodes: HashMap<&str, &Node> = meta
        .resolve
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();

    let root = meta.resolve.root.as_str();
    let mut seen = BTreeSet::from([root]);
    let mut todo = vec![root];
    while let Some(id) = todo.pop() {
        for dep in &nodes[id].deps {
            let linked = dep.dep_kinds.iter().any(|k| k.kind.is_none())
                && !packages[dep.pkg.as_str()].is_proc_macro();
            if linked && seen.insert(&dep.pkg) {
                todo.push(&dep.pkg);
            }
        }
    }
    seen.remove(root);

    let mut crates: Vec<&Package> = seen.into_iter().map(|id| packages[id]).collect();
    crates.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    crates
}

fn is_license_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "license",
        "licence",
        "copying",
        "copyright",
        "notice",
        "unlicense",
    ]
    .iter()
    .any(|stem| {
        name.strip_prefix(stem)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '.', '_']))
    })
}

/// XZ Utils ships the GPL and LGPL texts for its command line tools and build
/// scripts, which lzma-sys does not compile.
fn covers_unlinked_code(name: &str) -> bool {
    name.starts_with("COPYING.") && name.contains("GPL")
}

fn collect_license_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read crate directory") {
        let path = entry.expect("read crate entry").path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if path.is_dir() {
            collect_license_files(&path, found);
        } else if is_license_file(&name) && !covers_unlinked_code(&name) {
            found.push(path);
        }
    }
}

fn license_texts(krate: &Package) -> Vec<String> {
    let dir = krate.manifest_path.parent().expect("crate directory");
    let mut files = Vec::new();
    collect_license_files(dir, &mut files);
    if files.is_empty() {
        files.push(fixture(&krate.name));
    }
    files.sort();
    files.iter().map(|f| read_text(f)).collect()
}

/// License text of a component that does not ship it in its own files.
fn fixture(name: &str) -> PathBuf {
    repo().join("tests/fixtures/licenses").join(name)
}

fn read_text(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("license text {}: {e}", path.display()));
    let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    text.trim_matches('\n').trim_end().to_string()
}

fn render() -> String {
    let meta = metadata();
    let mut inventory = String::new();
    let mut components: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut add = |component: &str, text: String| {
        let users = components.entry(text.clone()).or_insert_with(|| {
            order.push(text);
            Vec::new()
        });
        if users.last().map(String::as_str) != Some(component) {
            users.push(component.to_string());
        }
    };

    inventory.push_str("  The Rust standard library: MIT OR Apache-2.0\n");
    add("The Rust standard library", read_text(&fixture("rust")));
    for krate in linked_crates(&meta) {
        let license = krate.license.as_deref().unwrap_or("see below");
        inventory.push_str(&format!("  {}: {license}\n", krate.label()));
        for text in license_texts(krate) {
            add(&krate.label(), text);
        }
    }

    let mut out = format!("{PREAMBLE}\nCOMPONENTS\n\n{inventory}\nLICENSE TEXTS\n");
    for text in &order {
        let users = components[text].join("\n");
        out.push_str(&format!("\n{RULE}\n{users}\n{RULE}\n\n{text}\n"));
    }
    out
}

#[test]
fn notices_match_the_linked_crates() {
    let path = repo().join("THIRD_PARTY_NOTICES");
    let want = render();
    if std::env::var_os("UPDATE_NOTICES").is_some() {
        fs::write(&path, want).unwrap();
        return;
    }
    let got = fs::read_to_string(&path).unwrap_or_default();
    let missing: Vec<&str> = want.lines().filter(|l| !got.contains(l)).take(10).collect();
    assert!(
        got == want,
        "THIRD_PARTY_NOTICES is stale, run `UPDATE_NOTICES=1 cargo test --test notices`; missing: {missing:#?}"
    );
}

#[test]
fn licenses_prints_the_license_and_the_notices() {
    let out = Command::new(env!("CARGO_BIN_EXE_skt"))
        .arg("licenses")
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("MIT License"), "{}", &text[..80]);
    assert!(text.contains("THIRD-PARTY NOTICES"));
    assert!(text.contains("\n  ring "));
}

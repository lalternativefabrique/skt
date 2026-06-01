//! Declarative TOML backend. A tool is described by a `<name>.toml`
//! recipe (proto-style schema, §3.1 of the design): per-OS asset/checksum
//! templates plus an `[install]` block with the download/checksum URLs and
//! an optional arch remap. The engine drives HTTP/hash/extract/cache; this
//! backend only renders the templates for a resolved version + target.
//!
//! ## OS / arch tokens
//!
//! The engine hands a backend the already-normalised target tokens:
//! OS in `{linux, darwin, windows}` and arch in `{amd64, arm64}` (see
//! `engine::platform`). To stay faithful to those tokens:
//!
//! - `[platform.<os>]` sections key on the engine OS token (`linux`,
//!   `darwin`). `macos` is accepted as an alias for `darwin` so recipes
//!   can read naturally.
//! - `[install.arch]` remap keys are the engine arch token (`amd64`,
//!   `arm64`) and map to the vendor's token (`64bit`, `x64`, …). The
//!   design's `x86_64`/`aarch64` example keys are normalised here.
//!
//! ## Registry resolution order
//!
//! `Recipe::resolve` looks up `<name>.toml` in order, first hit wins:
//! 1. external override dir (`$SKT_REGISTRY_DIR` or
//!    `~/.config/skt/registry/`),
//! 2. recipes embedded in the binary at build time,
//! 3. otherwise a hard, actionable error.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use include_dir::{include_dir, Dir};
use regex::Regex;
use serde::Deserialize;

use crate::backends::Backend;
use crate::engine::{http, Artifact, EngineError, Target};

/// Recipes baked into the binary at build time. Always available with no
/// external state (runner image / air-gapped runs).
static EMBEDDED: Dir = include_dir!("$CARGO_MANIFEST_DIR/recipes");

/// A parsed `<name>.toml` recipe.
#[derive(Debug, Clone, Deserialize)]
pub struct Recipe {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub platform: HashMap<String, Platform>,
    pub install: Install,
    #[serde(default)]
    pub resolve: Option<ResolveSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Platform {
    #[serde(rename = "download-file")]
    pub download_file: String,
    #[serde(rename = "checksum-file")]
    pub checksum_file: String,
    #[serde(rename = "exe-path")]
    pub exe_path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Install {
    #[serde(rename = "download-url")]
    pub download_url: String,
    #[serde(rename = "checksum-url")]
    pub checksum_url: String,
    /// `combined` (default): the checksum file lists `<hex>  <file>` per
    /// line; we pick the line matching the download file. `single`: the
    /// checksum file is the digest for this one asset (bare hex, or
    /// `<hex>  <file>` we take the first field of).
    #[serde(rename = "checksum-style", default)]
    pub checksum_style: ChecksumStyle,
    /// Engine-arch (`amd64`/`arm64`) → vendor token remap. Empty = identity.
    #[serde(default)]
    pub arch: HashMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ChecksumStyle {
    #[default]
    Combined,
    Single,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResolveSpec {
    #[serde(rename = "git-url")]
    pub git_url: Option<String>,
    #[serde(rename = "version-pattern")]
    pub version_pattern: Option<String>,
}

impl Recipe {
    /// Resolve a recipe by tool name. External override dir wins over the
    /// embedded set; an unknown tool is a hard error naming both sources.
    pub fn resolve(name: &str) -> Result<Recipe, EngineError> {
        let file = format!("{name}.toml");
        let ext_dir = external_registry_dir();
        let ext_path = ext_dir.join(&file);
        if let Ok(body) = std::fs::read_to_string(&ext_path) {
            return Self::parse(&body)
                .map_err(|e| EngineError::Resolve(format!("recipe {}: {e}", ext_path.display())));
        }
        if let Some(f) = EMBEDDED.get_file(&file) {
            let body = f
                .contents_utf8()
                .ok_or_else(|| EngineError::Resolve(format!("embedded recipe {file} not utf-8")))?;
            return Self::parse(body)
                .map_err(|e| EngineError::Resolve(format!("embedded recipe {file}: {e}")));
        }
        Err(EngineError::UnknownTool(format!(
            "tool \"{name}\" has no recipe (looked in {} and embedded registry); write a {file}",
            ext_dir.display()
        )))
    }

    /// Parse + validate a recipe from a TOML string. Used by `resolve` and
    /// by tests with offline fixtures.
    pub fn parse(body: &str) -> Result<Recipe, String> {
        let recipe: Recipe = toml::from_str(body).map_err(|e| e.to_string())?;
        if recipe.name.is_empty() {
            return Err("recipe missing name".into());
        }
        if recipe.platform.is_empty() {
            return Err(format!(
                "recipe {} has no [platform.*] section",
                recipe.name
            ));
        }
        Ok(recipe)
    }

    /// The platform block for an OS token, honouring the `macos`→`darwin`
    /// alias.
    fn platform(&self, os: &str) -> Result<&Platform, EngineError> {
        if let Some(p) = self.platform.get(os) {
            return Ok(p);
        }
        if os == "darwin" {
            if let Some(p) = self.platform.get("macos") {
                return Ok(p);
            }
        }
        Err(EngineError::Resolve(format!(
            "recipe {} has no [platform.{os}] section",
            self.name
        )))
    }

    /// Remap the engine arch token to the vendor token for this recipe.
    fn vendor_arch(&self, arch: &str) -> String {
        self.install
            .arch
            .get(arch)
            .cloned()
            .unwrap_or_else(|| arch.to_string())
    }
}

/// The declarative backend wrapping a resolved `Recipe`.
pub struct TomlBackend {
    recipe: Recipe,
}

impl TomlBackend {
    pub fn new(recipe: Recipe) -> Self {
        Self { recipe }
    }

    /// Build the full token table for (version, target) and render `tmpl`.
    /// `download_file`/`checksum_file` are computed first (they depend only
    /// on version/os/arch) so the URL templates can reference them.
    fn render_install(&self, resolved: &str, target: &Target) -> Result<Rendered, EngineError> {
        let platform = self.recipe.platform(&target.os)?;
        let mut tokens = self.base_tokens(resolved, target)?;

        let download_file = substitute(&platform.download_file, &tokens)?;
        let checksum_file = substitute(&platform.checksum_file, &tokens)?;
        tokens.insert("download_file", download_file.clone());
        tokens.insert("checksum_file", checksum_file.clone());

        let download_url = substitute(&self.recipe.install.download_url, &tokens)?;
        let checksum_url = substitute(&self.recipe.install.checksum_url, &tokens)?;

        Ok(Rendered {
            download_url,
            checksum_url,
            download_file,
        })
    }

    /// The platform/version/arch token table shared by URL rendering and
    /// exe-path rendering. `{download_file}`/`{checksum_file}` are added by
    /// `render_install` once it has computed them.
    fn base_tokens(
        &self,
        resolved: &str,
        target: &Target,
    ) -> Result<HashMap<&'static str, String>, EngineError> {
        let arch = self.recipe.vendor_arch(&target.arch);
        let (major, minor, patch) = split_version(resolved)?;
        let mut tokens: HashMap<&'static str, String> = HashMap::new();
        tokens.insert("version", resolved.to_string());
        tokens.insert("versionMajor", major);
        tokens.insert("versionMinor", minor);
        tokens.insert("versionPatch", patch);
        tokens.insert("arch", arch);
        tokens.insert("os", target.os.clone());
        Ok(tokens)
    }

    /// Render the platform's `exe-path` for (version, target), interpolating
    /// the same `{os}`/`{arch}`/`{version}` tokens as the download URL so a
    /// platform-encoded asset name (e.g. `buf-{os}-{arch}` → `buf-linux-amd64`,
    /// or the upstream `buf-Linux-x86_64` once arch-remapped) is matchable
    /// against the extracted/copied file.
    fn render_exe_path(&self, resolved: &str, target: &Target) -> Result<String, EngineError> {
        let platform = self.recipe.platform(&target.os)?;
        let tokens = self.base_tokens(resolved, target)?;
        substitute(&platform.exe_path, &tokens)
    }
}

struct Rendered {
    download_url: String,
    checksum_url: String,
    download_file: String,
}

impl Backend for TomlBackend {
    fn name(&self) -> &str {
        &self.recipe.name
    }

    /// Resolve a (possibly partial) pin. A full `x.y.z` pin passes through;
    /// otherwise we list the recipe's git tags and pick the highest tag
    /// whose normalised version matches the prefix. Tag listing needs the
    /// network, so a full pin stays fully offline.
    fn resolve_version(&self, requested: &str, _target: &Target) -> Result<String, EngineError> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(EngineError::Resolve(format!(
                "empty version for {}",
                self.recipe.name
            )));
        }
        if is_full_version(requested) {
            return Ok(requested.to_string());
        }
        resolve_partial(&self.recipe, requested)
    }

    fn artifact(&self, resolved: &str, target: &Target) -> Result<Artifact, EngineError> {
        let r = self.render_install(resolved, target)?;
        let body = http::fetch_string(&r.checksum_url)?;
        let sha256 = extract_checksum(
            &body,
            &r.download_file,
            self.recipe.install.checksum_style,
            &self.recipe.name,
        )?;
        Ok(Artifact {
            url: r.download_url,
            sha256,
            filename: r.download_file,
        })
    }

    fn locate_exe(
        &self,
        extracted: &[PathBuf],
        slot_dir: &Path,
        resolved: &str,
        target: &Target,
    ) -> Result<PathBuf, EngineError> {
        // Render the platform's exe-path with the same token table the
        // download URL uses (`{os}`/`{arch}`/`{version}`…). A `Raw` download
        // is copied into the slot under its asset name (e.g.
        // `buf-Linux-x86_64`), so the exe-path that locates it carries those
        // same platform tokens — they MUST be rendered, or the literal
        // `buf-{os}-{arch}` never matches the rendered filename on disk.
        let want_suffix = self.render_exe_path(resolved, target)?;
        let want = slot_dir.join(&want_suffix);
        if extracted.iter().any(|p| p == &want) {
            return Ok(want);
        }
        let matches: Vec<&PathBuf> = extracted
            .iter()
            .filter(|p| p.ends_with(Path::new(&want_suffix)) || ends_with_file(p, &want_suffix))
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(EngineError::Locate(format!(
                "{} binary (exe-path {want_suffix}) not found under {} ({} entries)",
                self.recipe.name,
                slot_dir.display(),
                extracted.len()
            ))),
            many => Err(EngineError::Locate(format!(
                "{} exe-path {want_suffix} matched {} entries; recipe is ambiguous",
                self.recipe.name,
                many.len()
            ))),
        }
    }
}

/// True if `p`'s final component equals the final component of `suffix`.
/// Covers tokenised exe-paths (e.g. `{os}-{arch}/helm`) whose only stable
/// part is the binary name.
fn ends_with_file(p: &Path, suffix: &str) -> bool {
    let want = Path::new(suffix).file_name();
    match (p.file_name(), want) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// External registry dir: `$SKT_REGISTRY_DIR` if set, else
/// `~/.config/skt/registry`. Returned even if it doesn't exist so the
/// not-found error can name it.
fn external_registry_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SKT_REGISTRY_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("skt").join("registry")
}

/// Substitute `{token}` occurrences. An unknown token is an error rather
/// than a silent passthrough, so a recipe typo surfaces immediately.
fn substitute(template: &str, tokens: &HashMap<&str, String>) -> Result<String, EngineError> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('}').ok_or_else(|| {
            EngineError::Resolve(format!("unterminated token in template: {template}"))
        })?;
        let key = &after[..end];
        let value = tokens.get(key).ok_or_else(|| {
            EngineError::Resolve(format!("unknown token {{{key}}} in template: {template}"))
        })?;
        out.push_str(value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Split a full `major.minor.patch` (extra suffix allowed) into its three
/// leading numeric components for the `{versionMajor/Minor/Patch}` tokens.
fn split_version(version: &str) -> Result<(String, String, String), EngineError> {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts = core.split('.');
    let major = parts.next().unwrap_or("").to_string();
    let minor = parts.next().unwrap_or("").to_string();
    let patch = parts.next().unwrap_or("").to_string();
    if major.is_empty() {
        return Err(EngineError::Resolve(format!(
            "malformed version: {version}"
        )));
    }
    Ok((major, minor, patch))
}

/// True for a fully pinned `x.y.z` (numeric, three components).
fn is_full_version(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Normalise a git tag to its `x.y.z` version via the recipe's
/// `version-pattern` (named groups `major`/`minor`/`patch`). The full
/// version is capture group 1.
pub fn normalize_tag(pattern: &Regex, tag: &str) -> Option<String> {
    let caps = pattern.captures(tag)?;
    caps.get(1).map(|m| m.as_str().to_string())
}

/// Resolve a partial pin (e.g. `0.70` or `1`) by listing the recipe's git
/// tags and selecting the highest concrete version sharing the prefix.
fn resolve_partial(recipe: &Recipe, requested: &str) -> Result<String, EngineError> {
    let spec = recipe.resolve.as_ref().ok_or_else(|| {
        EngineError::Resolve(format!(
            "{} has no [resolve] block; pin a full x.y.z version",
            recipe.name
        ))
    })?;
    let git_url = spec
        .git_url
        .as_ref()
        .ok_or_else(|| EngineError::Resolve(format!("{} [resolve] has no git-url", recipe.name)))?;
    let pattern = compile_pattern(spec, &recipe.name)?;

    let tags = http::list_git_tags(git_url)?;
    let mut versions: Vec<(u64, u64, u64)> = tags
        .iter()
        .filter_map(|t| normalize_tag(&pattern, t))
        .filter(|v| version_has_prefix(v, requested))
        .filter_map(|v| parse_triple(&v))
        .collect();
    versions.sort_unstable();
    match versions.last() {
        Some((a, b, c)) => Ok(format!("{a}.{b}.{c}")),
        None => Err(EngineError::Resolve(format!(
            "{}: no tag matches \"{requested}\"",
            recipe.name
        ))),
    }
}

fn compile_pattern(spec: &ResolveSpec, name: &str) -> Result<Regex, EngineError> {
    let raw = spec
        .version_pattern
        .as_ref()
        .ok_or_else(|| EngineError::Resolve(format!("{name} [resolve] has no version-pattern")))?;
    Regex::new(raw)
        .map_err(|e| EngineError::Resolve(format!("{name} version-pattern invalid: {e}")))
}

/// True if `version` (x.y.z) starts with the dotted `prefix` on component
/// boundaries (`1` matches `1.2.3`; `1.2` matches `1.2.3` but not `1.20.0`).
fn version_has_prefix(version: &str, prefix: &str) -> bool {
    let vp: Vec<&str> = version.split('.').collect();
    let pp: Vec<&str> = prefix.split('.').collect();
    if pp.len() > vp.len() {
        return false;
    }
    vp.iter().zip(pp.iter()).all(|(v, p)| v == p)
}

fn parse_triple(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    Some((a, b, c))
}

/// Pick the sha256 for `filename` from a checksum file body.
pub fn extract_checksum(
    body: &str,
    filename: &str,
    style: ChecksumStyle,
    tool: &str,
) -> Result<String, EngineError> {
    match style {
        ChecksumStyle::Single => {
            // First whitespace-delimited token of the (possibly single)
            // line. Covers bare-hex (kubectl) and `<hex>  <file>` (helm).
            body.split_whitespace()
                .next()
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EngineError::Resolve(format!("{tool}: empty checksum file")))
        }
        ChecksumStyle::Combined => {
            for line in body.lines() {
                let mut fields = line.split_whitespace();
                let hex = match fields.next() {
                    Some(h) => h,
                    None => continue,
                };
                // The filename field may carry a leading `*` (binary mode).
                if let Some(name) = fields.next() {
                    let name = name.trim_start_matches('*');
                    if name == filename {
                        return Ok(hex.to_string());
                    }
                }
            }
            Err(EngineError::Resolve(format!(
                "{tool}: checksum for {filename} not in checksum file"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(os: &str, arch: &str) -> Target {
        Target {
            os: os.to_string(),
            arch: arch.to_string(),
        }
    }

    const TRIVY: &str = include_str!("../../recipes/trivy.toml");
    const HELM: &str = include_str!("../../recipes/helm.toml");
    const KUBECTL: &str = include_str!("../../recipes/kubectl.toml");
    const BUN: &str = include_str!("../../recipes/bun.toml");
    const GOLANGCI_LINT: &str = include_str!("../../recipes/golangci-lint.toml");
    const AIR: &str = include_str!("../../recipes/air.toml");
    const OPENTOFU: &str = include_str!("../../recipes/opentofu.toml");
    const DIVE: &str = include_str!("../../recipes/dive.toml");
    const TASK: &str = include_str!("../../recipes/task.toml");
    const JUST: &str = include_str!("../../recipes/just.toml");

    #[test]
    fn renders_trivy_linux_amd64() {
        let recipe = Recipe::parse(TRIVY).unwrap();
        let be = TomlBackend::new(recipe);
        let r = be
            .render_install("0.70.0", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(r.download_file, "trivy_0.70.0_Linux-64bit.tar.gz");
        assert_eq!(
            r.download_url,
            "https://github.com/aquasecurity/trivy/releases/download/v0.70.0/trivy_0.70.0_Linux-64bit.tar.gz"
        );
        assert_eq!(
            r.checksum_url,
            "https://github.com/aquasecurity/trivy/releases/download/v0.70.0/trivy_0.70.0_checksums.txt"
        );
    }

    #[test]
    fn arch_remap_applies() {
        let recipe = Recipe::parse(TRIVY).unwrap();
        let be = TomlBackend::new(recipe);
        let r = be
            .render_install("0.70.0", &target("linux", "arm64"))
            .unwrap();
        assert_eq!(r.download_file, "trivy_0.70.0_Linux-ARM64.tar.gz");
    }

    #[test]
    fn macos_alias_resolves_darwin() {
        // trivy uses [platform.darwin]; ensure a darwin target renders the
        // macOS asset name.
        let recipe = Recipe::parse(TRIVY).unwrap();
        let be = TomlBackend::new(recipe);
        let r = be
            .render_install("0.70.0", &target("darwin", "arm64"))
            .unwrap();
        assert_eq!(r.download_file, "trivy_0.70.0_macOS-ARM64.tar.gz");
    }

    #[test]
    fn helm_tokenises_os_arch_in_url_and_exe() {
        let recipe = Recipe::parse(HELM).unwrap();
        let be = TomlBackend::new(recipe);
        let r = be
            .render_install("3.16.0", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(
            r.download_url,
            "https://get.helm.sh/helm-v3.16.0-linux-amd64.tar.gz"
        );
        assert_eq!(
            r.checksum_url,
            "https://get.helm.sh/helm-v3.16.0-linux-amd64.tar.gz.sha256"
        );
    }

    #[test]
    fn helm_exe_path_tokenises() {
        // exe-path carries {os}/{arch}; verify it renders so locate can
        // match the extracted linux-amd64/helm.
        let recipe = Recipe::parse(HELM).unwrap();
        let platform = recipe.platform("linux").unwrap();
        let mut tokens: HashMap<&str, String> = HashMap::new();
        tokens.insert("os", "linux".into());
        tokens.insert("arch", "amd64".into());
        assert_eq!(
            substitute(&platform.exe_path, &tokens).unwrap(),
            "linux-amd64/helm"
        );
    }

    #[test]
    fn kubectl_raw_binary_urls() {
        let recipe = Recipe::parse(KUBECTL).unwrap();
        let be = TomlBackend::new(recipe);
        let r = be
            .render_install("1.31.0", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(
            r.download_url,
            "https://dl.k8s.io/release/v1.31.0/bin/linux/amd64/kubectl"
        );
        assert_eq!(
            r.checksum_url,
            "https://dl.k8s.io/release/v1.31.0/bin/linux/amd64/kubectl.sha256"
        );
    }

    #[test]
    fn bun_zip_arch_remap() {
        let recipe = Recipe::parse(BUN).unwrap();
        let be = TomlBackend::new(recipe);
        let r = be
            .render_install("1.1.0", &target("linux", "arm64"))
            .unwrap();
        assert_eq!(r.download_file, "bun-linux-aarch64.zip");
    }

    #[test]
    fn unknown_token_errors() {
        let mut tokens: HashMap<&str, String> = HashMap::new();
        tokens.insert("version", "1.0.0".into());
        let err = substitute("x-{nope}", &tokens).unwrap_err();
        assert!(err.to_string().contains("unknown token"));
    }

    #[test]
    fn version_split_components() {
        assert_eq!(
            split_version("1.31.5").unwrap(),
            ("1".into(), "31".into(), "5".into())
        );
    }

    #[test]
    fn full_version_detection() {
        assert!(is_full_version("0.70.0"));
        assert!(!is_full_version("0.70"));
        assert!(!is_full_version("1"));
        assert!(!is_full_version("1.x.0"));
    }

    #[test]
    fn version_pattern_extracts_from_tag() {
        let recipe = Recipe::parse(TRIVY).unwrap();
        let spec = recipe.resolve.unwrap();
        let re = compile_pattern(&spec, "trivy").unwrap();
        assert_eq!(normalize_tag(&re, "v0.70.0").as_deref(), Some("0.70.0"));
        assert_eq!(normalize_tag(&re, "v0.70.0-rc1"), None);
        assert_eq!(normalize_tag(&re, "nightly"), None);
    }

    #[test]
    fn bun_tag_pattern_strips_prefix() {
        let recipe = Recipe::parse(BUN).unwrap();
        let spec = recipe.resolve.unwrap();
        let re = compile_pattern(&spec, "bun").unwrap();
        assert_eq!(normalize_tag(&re, "bun-v1.1.0").as_deref(), Some("1.1.0"));
        assert_eq!(normalize_tag(&re, "v1.1.0"), None);
    }

    #[test]
    fn prefix_matches_on_component_boundary() {
        assert!(version_has_prefix("1.2.3", "1"));
        assert!(version_has_prefix("1.2.3", "1.2"));
        assert!(!version_has_prefix("1.20.0", "1.2"));
        assert!(!version_has_prefix("1.2.3", "1.2.3.4"));
    }

    #[test]
    fn checksum_combined_two_space() {
        let body = "8b43..aa9  trivy_0.70.0_Linux-64bit.tar.gz\n2f6b..fc8  trivy_0.70.0_Linux-ARM64.tar.gz\n";
        let sha = extract_checksum(
            body,
            "trivy_0.70.0_Linux-64bit.tar.gz",
            ChecksumStyle::Combined,
            "trivy",
        )
        .unwrap();
        assert_eq!(sha, "8b43..aa9");
    }

    #[test]
    fn checksum_combined_missing_errors() {
        let body = "abc  other.tar.gz\n";
        assert!(extract_checksum(body, "want.tar.gz", ChecksumStyle::Combined, "t").is_err());
    }

    #[test]
    fn checksum_single_bare_hex() {
        let sha =
            extract_checksum("7c27adc6\n", "kubectl", ChecksumStyle::Single, "kubectl").unwrap();
        assert_eq!(sha, "7c27adc6");
    }

    #[test]
    fn checksum_single_hex_and_filename() {
        // helm .sha256sum is `<hex>  <file>`; single style takes field 1.
        let sha = extract_checksum(
            "327cfbc7  helm-v3.16.0-linux-amd64.tar.gz\n",
            "helm-v3.16.0-linux-amd64.tar.gz",
            ChecksumStyle::Single,
            "helm",
        )
        .unwrap();
        assert_eq!(sha, "327cfbc7");
    }

    #[test]
    fn checksum_combined_strips_binary_marker() {
        let body = "deadbeef *asset.tar.gz\n";
        let sha = extract_checksum(body, "asset.tar.gz", ChecksumStyle::Combined, "t").unwrap();
        assert_eq!(sha, "deadbeef");
    }

    #[test]
    fn render_exe_path_interpolates_platform_tokens() {
        // A raw-binary recipe whose exe-path encodes the platform, like the
        // buf/cosign/hadolint family. With arch remap amd64→x86_64 and
        // os linux, the literal `buf-{os}-{arch}` must render to the asset
        // name the engine copies into the slot.
        let body = r#"
name = "buf"
type = "github-release"

[platform.linux]
download-file = "buf-{os}-{arch}"
checksum-file = "sha256.txt"
exe-path = "buf-{os}-{arch}"

[platform.darwin]
download-file = "buf-{os}-{arch}"
checksum-file = "sha256.txt"
exe-path = "buf-{os}-{arch}"

[install]
download-url = "https://example.com/{download_file}"
checksum-url = "https://example.com/{checksum_file}"

[install.arch]
amd64 = "x86_64"
arm64 = "aarch64"
"#;
        let recipe = Recipe::parse(body).unwrap();
        let be = TomlBackend::new(recipe);
        assert_eq!(
            be.render_exe_path("1.0.0", &target("linux", "amd64"))
                .unwrap(),
            "buf-linux-x86_64"
        );
        assert_eq!(
            be.render_exe_path("1.0.0", &target("darwin", "arm64"))
                .unwrap(),
            "buf-darwin-aarch64"
        );
    }

    #[test]
    fn locate_exe_matches_rendered_raw_asset() {
        // The Raw download is copied to <slot>/buf-Linux-x86_64-style name;
        // here amd64→x86_64, so locate must match the rendered exe-path
        // against the file the engine placed in the slot.
        let body = r#"
name = "buf"
type = "github-release"

[platform.linux]
download-file = "buf-{os}-{arch}"
checksum-file = "sha256.txt"
exe-path = "buf-{os}-{arch}"

[install]
download-url = "https://example.com/{download_file}"
checksum-url = "https://example.com/{checksum_file}"

[install.arch]
amd64 = "x86_64"
"#;
        let recipe = Recipe::parse(body).unwrap();
        let be = TomlBackend::new(recipe);
        let slot = PathBuf::from("/tmp/skt-slot");
        // The engine's Raw extract names the file after download-file.
        let extracted = vec![slot.join("buf-linux-x86_64")];
        let found = be
            .locate_exe(&extracted, &slot, "1.0.0", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(found, slot.join("buf-linux-x86_64"));
    }

    #[test]
    fn locate_exe_unrendered_literal_would_not_match() {
        // Guard the regression: a slot file named with rendered tokens must
        // NOT be found if we (wrongly) matched the literal `{os}`/`{arch}`.
        // Here we feed an extracted set with only the rendered name; the
        // match succeeds only because render happens before comparison.
        let body = r#"
name = "buf"
type = "github-release"

[platform.linux]
download-file = "buf-{os}-{arch}"
checksum-file = "sha256.txt"
exe-path = "buf-{os}-{arch}"

[install]
download-url = "https://example.com/{download_file}"
checksum-url = "https://example.com/{checksum_file}"
"#;
        let recipe = Recipe::parse(body).unwrap();
        let be = TomlBackend::new(recipe);
        let slot = PathBuf::from("/tmp/skt-slot");
        // No arch remap → arch token is the engine token `amd64`.
        let extracted = vec![slot.join("buf-linux-amd64")];
        let found = be
            .locate_exe(&extracted, &slot, "1.0.0", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(found, slot.join("buf-linux-amd64"));
    }

    #[test]
    fn missing_platform_section_errors() {
        let recipe = Recipe::parse(TRIVY).unwrap();
        let err = recipe.platform("windows").unwrap_err();
        assert!(err.to_string().contains("platform.windows"));
    }

    #[test]
    fn renders_golangci_lint_linux_amd64() {
        let be = TomlBackend::new(Recipe::parse(GOLANGCI_LINT).unwrap());
        let r = be
            .render_install("2.12.2", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(r.download_file, "golangci-lint-2.12.2-linux-amd64.tar.gz");
        assert_eq!(
            r.download_url,
            "https://github.com/golangci/golangci-lint/releases/download/v2.12.2/golangci-lint-2.12.2-linux-amd64.tar.gz"
        );
        assert_eq!(
            r.checksum_url,
            "https://github.com/golangci/golangci-lint/releases/download/v2.12.2/golangci-lint-2.12.2-checksums.txt"
        );
    }

    #[test]
    fn golangci_lint_exe_path_tokenises_subdir() {
        // exe-path carries the versioned subdir; verify it renders so locate
        // can match the extracted golangci-lint-<v>-<os>-<arch>/golangci-lint.
        let recipe = Recipe::parse(GOLANGCI_LINT).unwrap();
        let platform = recipe.platform("linux").unwrap();
        let mut tokens: HashMap<&str, String> = HashMap::new();
        tokens.insert("version", "2.12.2".into());
        tokens.insert("os", "linux".into());
        tokens.insert("arch", "amd64".into());
        assert_eq!(
            substitute(&platform.exe_path, &tokens).unwrap(),
            "golangci-lint-2.12.2-linux-amd64/golangci-lint"
        );
    }

    #[test]
    fn renders_air_linux_amd64() {
        let be = TomlBackend::new(Recipe::parse(AIR).unwrap());
        let r = be
            .render_install("1.65.3", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(r.download_file, "air_1.65.3_linux_amd64.tar.gz");
        assert_eq!(
            r.download_url,
            "https://github.com/air-verse/air/releases/download/v1.65.3/air_1.65.3_linux_amd64.tar.gz"
        );
        assert_eq!(
            r.checksum_url,
            "https://github.com/air-verse/air/releases/download/v1.65.3/air_1.65.3_checksums.txt"
        );
    }

    #[test]
    fn renders_opentofu_linux_amd64() {
        let be = TomlBackend::new(Recipe::parse(OPENTOFU).unwrap());
        let r = be
            .render_install("1.12.1", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(r.download_file, "tofu_1.12.1_linux_amd64.tar.gz");
        assert_eq!(
            r.download_url,
            "https://github.com/opentofu/opentofu/releases/download/v1.12.1/tofu_1.12.1_linux_amd64.tar.gz"
        );
        assert_eq!(
            r.checksum_url,
            "https://github.com/opentofu/opentofu/releases/download/v1.12.1/tofu_1.12.1_SHA256SUMS"
        );
    }

    #[test]
    fn renders_dive_darwin_arm64() {
        let be = TomlBackend::new(Recipe::parse(DIVE).unwrap());
        let r = be
            .render_install("0.13.1", &target("darwin", "arm64"))
            .unwrap();
        assert_eq!(r.download_file, "dive_0.13.1_darwin_arm64.tar.gz");
        assert_eq!(
            r.download_url,
            "https://github.com/wagoodman/dive/releases/download/v0.13.1/dive_0.13.1_darwin_arm64.tar.gz"
        );
    }

    #[test]
    fn renders_task_versionless_asset() {
        // go-task asset name carries no version; the URL tag still does.
        let be = TomlBackend::new(Recipe::parse(TASK).unwrap());
        let r = be
            .render_install("3.51.1", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(r.download_file, "task_linux_amd64.tar.gz");
        assert_eq!(
            r.download_url,
            "https://github.com/go-task/task/releases/download/v3.51.1/task_linux_amd64.tar.gz"
        );
        assert_eq!(
            r.checksum_url,
            "https://github.com/go-task/task/releases/download/v3.51.1/task_checksums.txt"
        );
    }

    #[test]
    fn renders_just_rust_triples_per_os() {
        let be = TomlBackend::new(Recipe::parse(JUST).unwrap());
        let linux = be
            .render_install("1.51.0", &target("linux", "amd64"))
            .unwrap();
        assert_eq!(
            linux.download_file,
            "just-1.51.0-x86_64-unknown-linux-musl.tar.gz"
        );
        // No leading v in the tag for just.
        assert_eq!(
            linux.download_url,
            "https://github.com/casey/just/releases/download/1.51.0/just-1.51.0-x86_64-unknown-linux-musl.tar.gz"
        );
        let darwin = be
            .render_install("1.51.0", &target("darwin", "arm64"))
            .unwrap();
        assert_eq!(
            darwin.download_file,
            "just-1.51.0-aarch64-apple-darwin.tar.gz"
        );
    }
}

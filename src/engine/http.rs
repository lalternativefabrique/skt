//! Minimal synchronous HTTP layer over ureq. No async runtime. Also hosts
//! `list_git_tags` (via `git ls-remote`), used by the declarative backend
//! to resolve partial version pins from a recipe's `git-url`.

use std::io::Read;
use std::process::Command;
use std::time::Duration;

use crate::engine::EngineError;

const TIMEOUT: Duration = Duration::from_secs(30);

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(TIMEOUT)
        .timeout_read(TIMEOUT)
        .timeout_write(TIMEOUT)
        .build()
}

/// GET `url` and return the full response body as a string. Used for
/// version manifests (the go.dev index is ~50KB and needs the full body).
pub fn fetch_string(url: &str) -> Result<String, EngineError> {
    let resp = agent()
        .get(url)
        .call()
        .map_err(|e| EngineError::Http(format!("GET {url}: {e}")))?;
    resp.into_string()
        .map_err(|e| EngineError::Http(format!("read body {url}: {e}")))
}

/// GET `url` and return a reader over the response body for streaming
/// download (so the caller can hash + write without buffering it all).
pub fn fetch_reader(url: &str) -> Result<Box<dyn Read + Send>, EngineError> {
    let resp = agent()
        .get(url)
        .call()
        .map_err(|e| EngineError::Http(format!("GET {url}: {e}")))?;
    Ok(Box::new(resp.into_reader()))
}

/// List the tag names of a remote git repo via `git ls-remote --tags`.
/// Used only on the partial-version-resolution path; a full `x.y.z` pin
/// never reaches here. Requires `git` on PATH (present in dev + runner
/// images); a missing binary surfaces as a clear error.
pub fn list_git_tags(git_url: &str) -> Result<Vec<String>, EngineError> {
    let out = Command::new("git")
        .args(["ls-remote", "--tags", "--refs", git_url])
        .output()
        .map_err(|e| EngineError::Http(format!("git ls-remote {git_url}: {e}")))?;
    if !out.status.success() {
        return Err(EngineError::Http(format!(
            "git ls-remote {git_url}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(parse_ls_remote_tags(&text))
}

/// Parse `git ls-remote --tags` output (`<sha>\trefs/tags/<name>` per
/// line) into bare tag names. Split out for offline unit testing.
pub fn parse_ls_remote_tags(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split('\t').nth(1))
        .filter_map(|r| r.strip_prefix("refs/tags/"))
        .map(|t| t.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ls_remote_tag_refs() {
        let text = "deadbeef\trefs/tags/v0.70.0\ncafebabe\trefs/tags/v0.69.1\n";
        assert_eq!(
            parse_ls_remote_tags(text),
            vec!["v0.70.0".to_string(), "v0.69.1".to_string()]
        );
    }

    #[test]
    fn ignores_non_tag_lines() {
        let text = "deadbeef\trefs/heads/main\ncafebabe\trefs/tags/v1.0.0\n";
        assert_eq!(parse_ls_remote_tags(text), vec!["v1.0.0".to_string()]);
    }
}

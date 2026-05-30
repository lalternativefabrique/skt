//! skt — skalpai toolchain. Library surface for the engine and backends so
//! integration tests can drive them without the CLI.

pub mod backends;
pub mod cli;
pub mod engine;

/// Parse a `<tool>@<version>` spec into its parts. The version is required
/// — an unpinned tool is rejected (sklp always pins).
pub fn parse_spec(spec: &str) -> Result<(String, String), String> {
    match spec.split_once('@') {
        Some((tool, version)) if !tool.is_empty() && !version.is_empty() => {
            Ok((tool.to_string(), version.to_string()))
        }
        _ => Err(format!(
            "invalid spec \"{spec}\": expected <tool>@<version> (e.g. go@1.25.5)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tool_and_version() {
        assert_eq!(
            parse_spec("go@1.25.5").unwrap(),
            ("go".into(), "1.25.5".into())
        );
    }

    #[test]
    fn rejects_missing_version() {
        assert!(parse_spec("go").is_err());
        assert!(parse_spec("go@").is_err());
        assert!(parse_spec("@1.0").is_err());
    }
}

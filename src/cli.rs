//! CLI surface (clap derive) and command dispatch.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use crate::engine::cache::default_cache_dir;
use crate::engine::exec_env::ExecEnv;
use crate::engine::inventory::{self, Selector};
use crate::engine::reporter::{self, CleanReport, ListEntry};
use crate::engine::Target;
use crate::{backends, parse_spec};

#[derive(Parser)]
#[command(
    name = "skt",
    version,
    about = "skalpai toolchain — install and report tool binaries"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Resolve a <tool>@<version> pin without installing.
    Resolve {
        /// Tool spec, e.g. go@1.25.5
        spec: String,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Install <tool>@<version>: download, verify, extract, cache, report.
    Install {
        /// Tool spec, e.g. go@1.25.5
        spec: String,
        /// Cache root (default: $XDG_CACHE_HOME/skt or ~/.cache/skt).
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Go build tags for tools compiled with `go install`, comma-separated
        /// (e.g. postgres). Part of the cache key: a tagged build never shares
        /// a slot with an untagged one.
        #[arg(long)]
        tags: Option<String>,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Print the binary path for <tool>@<version>, installing if needed.
    Bin {
        /// Tool spec, e.g. go@1.25.5
        spec: String,
        /// Cache root (default: $XDG_CACHE_HOME/skt or ~/.cache/skt).
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Emit the full install JSON instead of just the path.
        #[arg(long)]
        json: bool,
    },
    /// List tools already installed in the cache (no network).
    List {
        /// Cache root (default: $XDG_CACHE_HOME/skt or ~/.cache/skt).
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Purge cached tools. Requires a target or --all (never purges by default).
    Clean {
        /// What to purge: <tool> or <tool>@<version>. Omit with --all.
        target: Option<String>,
        /// Purge the entire skt cache.
        #[arg(long)]
        all: bool,
        /// Cache root (default: $XDG_CACHE_HOME/skt or ~/.cache/skt).
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
    /// Run a command with <tool>@<version>'s bin dir prepended to PATH.
    Exec {
        /// Tool spec, e.g. go@1.25.5
        spec: String,
        /// Cache root (default: $XDG_CACHE_HOME/skt or ~/.cache/skt).
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// The command and its arguments, after `--`. `trailing_var_arg`
        /// captures everything past the spec/flags verbatim, and
        /// `allow_hyphen_values` lets the child command carry its own flags
        /// (e.g. `-- go build -v`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Print the license of skt and of the software it contains.
    Licenses,
}

impl Cli {
    pub fn run(self) -> Result<()> {
        let target = Target::host().context("detect host platform")?;
        match self.command {
            Command::Resolve { spec, json } => {
                let (tool, version) = parse_spec(&spec).map_err(anyhow::Error::msg)?;
                let report = backends::resolve(&tool, &version, &target)
                    .with_context(|| format!("resolve {spec}"))?;
                if json {
                    println!("{}", report.to_json());
                } else {
                    println!(
                        "{} {} -> {}",
                        report.tool, report.requested, report.resolved
                    );
                }
                Ok(())
            }
            Command::Install {
                spec,
                cache_dir,
                tags,
                json,
            } => {
                let report = run_install(&spec, cache_dir, &target, tags.as_deref().unwrap_or(""))?;
                if json {
                    println!("{}", report.to_json());
                } else {
                    println!(
                        "{} {} -> {} ({}) bin: {}",
                        report.tool,
                        report.requested,
                        report.resolved,
                        if report.cached { "cached" } else { "installed" },
                        report.bin
                    );
                }
                Ok(())
            }
            Command::Bin {
                spec,
                cache_dir,
                json,
            } => {
                let report = run_install(&spec, cache_dir, &target, "")?;
                if json {
                    println!("{}", report.to_json());
                } else {
                    // Scriptable: only the absolute binary path, nothing else.
                    println!("{}", report.bin);
                }
                Ok(())
            }
            Command::List { cache_dir, json } => {
                let cache_root = resolve_cache_dir(cache_dir)?;
                let entries = inventory::list(&cache_root)
                    .with_context(|| format!("list {}", cache_root.display()))?;
                if json {
                    let out: Vec<ListEntry> =
                        entries.iter().map(ListEntry::from_inventory).collect();
                    println!("{}", reporter::list_to_json(&out));
                } else {
                    for e in &entries {
                        println!("{}\t{}\t{}", e.tool, e.version, e.bin.display());
                    }
                }
                Ok(())
            }
            Command::Clean {
                target: clean_target,
                all,
                cache_dir,
                json,
            } => {
                let cache_root = resolve_cache_dir(cache_dir)?;
                let selector = clean_selector(clean_target.as_deref(), all)?;
                let removed = inventory::clean(&cache_root, &selector)
                    .with_context(|| format!("clean {}", cache_root.display()))?;
                if json {
                    println!("{}", CleanReport::from_removed(&removed).to_json());
                } else if removed.paths.is_empty() {
                    println!("nothing to remove");
                } else {
                    for p in &removed.paths {
                        println!("removed {}", p.display());
                    }
                    println!("freed ~{} bytes", removed.freed_bytes);
                }
                Ok(())
            }
            Command::Exec {
                spec,
                cache_dir,
                command,
            } => {
                if command.is_empty() {
                    bail!("no command to run: pass it after `--`, e.g. skt exec go@1.25.5 -- go version");
                }
                let report = run_install(&spec, cache_dir, &target, "")?;
                let bin_dir = Path::new(&report.bin_dir);
                let code = run_exec(bin_dir, &command)
                    .with_context(|| format!("exec {}", command.join(" ")))?;
                std::process::exit(code);
            }
            Command::Licenses => print_licenses(),
        }
    }
}

fn print_licenses() -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(
        out,
        "{}\n{}",
        include_str!("../LICENSE"),
        include_str!("../THIRD_PARTY_NOTICES")
    )
    .context("print licenses")
}

/// Resolve the effective cache root from an optional override.
fn resolve_cache_dir(cache_dir: Option<PathBuf>) -> Result<PathBuf> {
    match cache_dir {
        Some(d) => Ok(d),
        None => default_cache_dir().context("resolve default cache dir"),
    }
}

/// Install (or warm-cache hit) a pinned tool, shared by install/bin/exec.
fn run_install(
    spec: &str,
    cache_dir: Option<PathBuf>,
    target: &Target,
    tags: &str,
) -> Result<crate::engine::reporter::InstallReport> {
    let (tool, version) = parse_spec(spec).map_err(anyhow::Error::msg)?;
    let cache_root = resolve_cache_dir(cache_dir)?;
    backends::install_tagged(&tool, &version, target, &cache_root, tags)
        .with_context(|| format!("install {spec}"))
}

/// Map the clean CLI args to a selector, enforcing the "explicit target"
/// safety rule: with neither a target nor --all we refuse to purge anything.
fn clean_selector(target: Option<&str>, all: bool) -> Result<Selector> {
    match (target, all) {
        (Some(_), true) => {
            bail!("pass either a target or --all, not both")
        }
        (None, true) => Ok(Selector::All),
        (Some(t), false) => match parse_spec(t) {
            Ok((tool, version)) => Ok(Selector::Pin { tool, version }),
            // No `@version` -> treat the whole token as a tool name.
            Err(_) if !t.is_empty() && !t.contains('@') => Ok(Selector::Tool(t.to_string())),
            Err(e) => bail!(e),
        },
        (None, false) => bail!(
            "nothing to clean: pass <tool>, <tool>@<version>, or --all (skt never purges everything by default)"
        ),
    }
}

/// Spawn `command` with `bin_dir` prepended to PATH and return its exit code
/// (128 + signal on a signal-terminated child, mirroring shell convention).
fn run_exec(bin_dir: &Path, command: &[String]) -> Result<i32> {
    let env = ExecEnv::new(bin_dir);
    let (program, args) = command.split_first().context("empty command after `--`")?;
    let status = ProcessCommand::new(program)
        .args(args)
        .env("PATH", &env.path)
        .status()
        .with_context(|| format!("spawn {program}"))?;
    Ok(exit_code(status))
}

/// Extract a process exit code, falling back to 128+signal on Unix.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_selector_pin() {
        assert_eq!(
            clean_selector(Some("go@1.25.5"), false).unwrap(),
            Selector::Pin {
                tool: "go".into(),
                version: "1.25.5".into()
            }
        );
    }

    #[test]
    fn clean_selector_tool_only() {
        assert_eq!(
            clean_selector(Some("go"), false).unwrap(),
            Selector::Tool("go".into())
        );
    }

    #[test]
    fn clean_selector_all() {
        assert_eq!(clean_selector(None, true).unwrap(), Selector::All);
    }

    #[test]
    fn clean_selector_requires_target_or_all() {
        assert!(clean_selector(None, false).is_err());
    }

    #[test]
    fn clean_selector_rejects_target_and_all_together() {
        assert!(clean_selector(Some("go"), true).is_err());
    }

    #[test]
    fn clean_selector_rejects_dangling_at() {
        // `go@` is a malformed pin, not a tool name.
        assert!(clean_selector(Some("go@"), false).is_err());
    }
}

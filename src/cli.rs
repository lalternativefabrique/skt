//! CLI surface (clap derive) and command dispatch.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::engine::cache::default_cache_dir;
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
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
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
                json,
            } => {
                let (tool, version) = parse_spec(&spec).map_err(anyhow::Error::msg)?;
                let cache_root = match cache_dir {
                    Some(d) => d,
                    None => default_cache_dir().context("resolve default cache dir")?,
                };
                let report = backends::install(&tool, &version, &target, &cache_root)
                    .with_context(|| format!("install {spec}"))?;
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
        }
    }
}

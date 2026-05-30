use anyhow::Result;
use clap::Parser;

use skt::cli::Cli;

fn main() -> Result<()> {
    Cli::parse().run()
}

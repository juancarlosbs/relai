pub mod adapters;
pub mod handoff;
pub mod integrations;
pub mod models;
pub mod paths;
pub mod redact;

use anyhow::Result;
use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "relai",
    version,
    about = "Fast, offline session handoff CLI for AI coding agents"
)]
pub struct Cli {}

pub fn run() -> Result<()> {
    let _cli = Cli::parse();
    Ok(())
}

pub fn format_error(err: &anyhow::Error) -> String {
    format!("error: {err:#}")
}

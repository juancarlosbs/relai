pub mod adapters;
pub mod cli;
pub mod handoff;
pub mod integrations;
pub mod launcher;
pub mod models;
pub mod paths;
pub mod redact;

pub fn format_error(err: &anyhow::Error) -> String {
    format!("error: {err:#}")
}

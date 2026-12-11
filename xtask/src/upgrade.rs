//! Three-way, read-only update plans. Never execute code from the proposed template.
use crate::Project;
use agent_mcp_xtask::{
    Result,
    upgrade::{self, TemplateCommand},
};
use clap::Subcommand;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum Template {
    /// Compare managed infrastructure with another trusted template checkout.
    Diff {
        #[arg(long)]
        from: PathBuf,
    },
    /// The first implementation deliberately requires dry-run; apply via a reviewed Git change.
    Upgrade {
        #[arg(long)]
        from: PathBuf,
        #[arg(long, required = true)]
        dry_run: bool,
    },
}

pub fn execute(project: &Project, command: Template) -> Result<()> {
    let command = match command {
        Template::Diff { from } => TemplateCommand::Diff { from },
        Template::Upgrade { from, dry_run } => TemplateCommand::Upgrade { from, dry_run },
    };
    println!("{}", upgrade::execute(project, command)?);
    Ok(())
}

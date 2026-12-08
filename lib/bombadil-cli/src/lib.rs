#![expect(clippy::exit, reason = "the command line interface sets exit codes")]

mod action_templates;
mod browser;
mod browser_trace;
mod duration;
mod fuzz_report;
mod inspect_server;
mod output_path;
mod shrink;
#[cfg(feature = "terminal")]
mod terminal;
mod trace;

use anyhow::Result;

/// Property-based testing for web UIs
#[derive(clap::Parser)]
#[command(name = "bombadil", version, about, long_about=None)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
#[expect(clippy::large_enum_variant, reason = "parsed once at startup")]
enum Command {
    /// Property-based testing for web UIs
    Browser {
        #[command(subcommand)]
        command: browser::BrowserCommand,
    },
    /// (EXPERIMENTAL) Property-based testing for terminal UIs
    #[cfg(feature = "terminal")]
    Terminal {
        #[command(subcommand)]
        command: terminal::Command,
    },
    /// Show the states of a binary trace file (any filename)
    Trace(trace::TraceArgs),
}

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Browser { command } => browser::run(command),
        #[cfg(feature = "terminal")]
        Command::Terminal { command } => {
            terminal::run(command);
            Ok(())
        }
        Command::Trace(args) => trace::run(args),
    }
}

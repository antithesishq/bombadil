mod action_templates;
mod api;
mod bidi;
mod browser;
mod browser_trace;
mod duration;
#[cfg(feature = "external")]
mod external;
mod fuzz_report;
mod inspect_server;
mod interrupt;
mod output_path;
mod quest;
mod shrink;
mod skill;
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
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Property-based testing for web UIs
    Browser {
        #[command(subcommand)]
        command: browser::BrowserCommand,
    },
    /// (EXPERIMENTAL) Property-based testing for web UIs over WebDriver BiDi
    Bidi {
        #[command(subcommand)]
        command: bidi::Command,
    },
    /// (EXPERIMENTAL) Property-based testing for apps with external drivers,
    /// such as SwiftUI, Jetpack Compose or Flutter apps
    #[cfg(feature = "external")]
    External {
        #[command(subcommand)]
        command: external::Command,
    },
    /// Property-based testing for terminal UIs
    #[cfg(feature = "terminal")]
    Terminal {
        #[command(subcommand)]
        command: terminal::Command,
    },
    /// Show the states of a binary trace file (any filename)
    Trace(trace::TraceArgs),
    /// Set up agents to use Bombadil, or print its agent guide
    Skill {
        #[command(subcommand)]
        command: skill::Command,
    },
    /// Look up the specification API built into this version of Bombadil
    Api {
        #[command(subcommand)]
        command: api::Command,
    },
}

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Browser { command } => browser::run(command),
        Command::Bidi { command } => bidi::run(command),
        #[cfg(feature = "external")]
        Command::External { command } => external::run(command),
        #[cfg(feature = "terminal")]
        Command::Terminal { command } => {
            terminal::run(command);
            Ok(())
        }
        Command::Trace(args) => trace::run(args),
        Command::Skill { command } => skill::run(command),
        Command::Api { command } => api::run(command),
    }
}

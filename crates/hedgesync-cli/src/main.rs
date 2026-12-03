//! hedgesync: a command-line client for HedgeDoc 1.

mod agents;
mod bridge;
mod browser_cookies;
mod clip_note;
mod commands;
mod context;
mod error;
mod event_line;
mod filters;
mod frontmatter;
mod interrupt;
mod jsregex;
mod line_diff;
mod macro_engine;
mod mcp;
mod note_assistant;
mod note_cache;
mod prank;
mod sections;
mod shell;
mod system_clipboard;
mod terminal;

use std::process::ExitCode;

use clap::Parser;

use crate::context::{Context, Global};

#[derive(Parser)]
#[command(
    name = "hedgesync",
    version,
    about = "HedgeDoc command-line client: live editing, notes over HTTP",
    after_help = "Run hedgesync <command> --help for a command's options.",
    max_term_width = 100
)]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: commands::Command,
}

fn main() -> ExitCode {
    // The bare version, as the TypeScript CLI printed it: its self-update
    // checks a downloaded binary by comparing this output to the version.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag] = args.as_slice() {
        if flag == "--version" || flag == "-V" {
            println!("{}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
    }
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        if e.kind() == clap::error::ErrorKind::InvalidSubcommand {
            // A command from a newer release (agents follow docs written
            // for the latest one).
            let _ = e.print();
            eprintln!(
                "\nThis is hedgesync {}; the command may be from a newer release. \
Update with: hedgesync self-update",
                env!("CARGO_PKG_VERSION")
            );
            std::process::exit(2);
        }
        e.exit()
    });
    let ctx = Context::new(&cli.global);
    match commands::run(&ctx, cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            ctx.report_error(&e);
            ExitCode::from(e.code)
        }
    }
}

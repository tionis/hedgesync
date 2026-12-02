//! The commands, one module per group.

mod http;
mod note;

use clap::Subcommand;

use crate::context::Context;
use crate::error::Result;

#[derive(Subcommand)]
pub enum Command {
    // Realtime commands (a live connection to the note).
    Get(note::Get),
    Set(note::Set),
    Append(note::Append),
    Prepend(note::Prepend),
    Info(note::Info),
    // HTTP commands.
    Download(http::Download),
    Publish(http::Publish),
    Me(http::Me),
}

pub fn run(ctx: &Context, command: Command) -> Result<()> {
    match command {
        Command::Get(c) => c.run(ctx),
        Command::Set(c) => c.run(ctx),
        Command::Append(c) => c.run(ctx),
        Command::Prepend(c) => c.run(ctx),
        Command::Info(c) => c.run(ctx),
        Command::Download(c) => c.run(ctx),
        Command::Publish(c) => c.run(ctx),
        Command::Me(c) => c.run(ctx),
    }
}

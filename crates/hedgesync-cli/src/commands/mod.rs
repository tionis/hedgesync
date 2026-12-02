//! The commands, one module per group.

mod auth;
mod http;
mod note;
pub mod settings;

use clap::Subcommand;

use crate::context::Context;
use crate::error::Result;

#[derive(Subcommand)]
pub enum Command {
    // Live commands (a realtime connection to the note).
    Get(note::Get),
    Set(note::Set),
    Append(note::Append),
    Prepend(note::Prepend),
    Insert(note::Insert),
    Replace(note::Replace),
    Line(note::Line),
    Info(settings::Info),
    Users(settings::Users),
    Authors(settings::Authors),
    Meta(settings::Meta),
    Permission(settings::Permission),
    Delete(settings::Delete),
    // HTTP commands.
    Login(auth::Login),
    Logout(auth::Logout),
    Sessions(auth::Sessions),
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
        Command::Insert(c) => c.run(ctx),
        Command::Replace(c) => c.run(ctx),
        Command::Line(c) => c.run(ctx),
        Command::Info(c) => c.run(ctx),
        Command::Users(c) => c.run(ctx),
        Command::Authors(c) => c.run(ctx),
        Command::Meta(c) => c.run(ctx),
        Command::Permission(c) => c.run(ctx),
        Command::Delete(c) => c.run(ctx),
        Command::Login(c) => c.run(ctx),
        Command::Logout(c) => c.run(ctx),
        Command::Sessions(c) => c.run(ctx),
        Command::Download(c) => c.run(ctx),
        Command::Publish(c) => c.run(ctx),
        Command::Me(c) => c.run(ctx),
    }
}

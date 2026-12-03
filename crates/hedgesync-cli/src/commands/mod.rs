//! The commands, one module per group.

mod agent;
mod assistant;
mod auth;
mod bridge;
mod clip;
mod editor;
pub mod files;
pub mod http;
mod live;
mod macros;
mod mcp;
mod mirror;
mod note;
mod prank;
mod requests;
mod self_update;
mod serve;
pub mod settings;
mod terminal;
mod transform;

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
    List(http::List),
    Search(http::Search),
    Cache(http::Cache),
    Download(http::Download),
    Create(http::Create),
    Upload(http::Upload),
    Publish(http::Publish),
    Revisions(http::Revisions),
    Me(http::Me),
    Export(http::Export),
    History(http::History),
    Pin(http::Pin),
    Unpin(http::Unpin),
    HistoryDelete(http::HistoryDelete),
    Status(http::Status),
    Watch(live::Watch),
    Exec(live::Exec),
    Edit(files::Edit),
    Share(files::Share),
    Mirror(mirror::Mirror),
    Clip(clip::Clip),
    Serve(serve::Serve),
    Bridge(bridge::Bridge),
    Editor(editor::Editor),
    Mcp(mcp::Mcp),
    Agent(agent::Agent),
    Assistant(assistant::Assistant),
    Requests(requests::Requests),
    Reply(requests::Reply),
    Transform(transform::Transform),
    Macro(macros::Macros),
    Terminal(terminal::Terminal),
    Prank(Box<prank::Prank>),
    SelfUpdate(self_update::SelfUpdate),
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
        Command::List(c) => c.run(ctx),
        Command::Search(c) => c.run(ctx),
        Command::Cache(c) => c.run(ctx),
        Command::Download(c) => c.run(ctx),
        Command::Create(c) => c.run(ctx),
        Command::Upload(c) => c.run(ctx),
        Command::Publish(c) => c.run(ctx),
        Command::Revisions(c) => c.run(ctx),
        Command::Me(c) => c.run(ctx),
        Command::Export(c) => c.run(ctx),
        Command::History(c) => c.run(ctx),
        Command::Pin(c) => c.run(ctx),
        Command::Unpin(c) => c.run(ctx),
        Command::HistoryDelete(c) => c.run(ctx),
        Command::Status(c) => c.run(ctx),
        Command::Watch(c) => c.run(ctx),
        Command::Exec(c) => c.run(ctx),
        Command::Edit(c) => c.run(ctx),
        Command::Share(c) => c.run(ctx),
        Command::Mirror(c) => c.run(ctx),
        Command::Clip(c) => c.run(ctx),
        Command::Serve(c) => c.run(ctx),
        Command::Bridge(c) => c.run(ctx),
        Command::Editor(c) => c.run(ctx),
        Command::Mcp(c) => c.run(ctx),
        Command::Agent(c) => c.run(ctx),
        Command::Assistant(c) => c.run(ctx),
        Command::Requests(c) => c.run(ctx),
        Command::Reply(c) => c.run(ctx),
        Command::Transform(c) => c.run(ctx),
        Command::Macro(c) => c.run(ctx),
        Command::Terminal(c) => c.run(ctx),
        Command::Prank(c) => c.run(ctx),
        Command::SelfUpdate(c) => c.run(ctx),
    }
}

/// Cancels `stop` on Ctrl+C, and on Unix also on SIGTERM and SIGHUP (how
/// supervisors and agent harnesses end a background process), so a command
/// can tidy up before it exits.
pub fn cancel_on_signals(stop: tokio_util::sync::CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let term = signal(SignalKind::terminate());
            let hup = signal(SignalKind::hangup());
            if let (Ok(mut term), Ok(mut hup)) = (term, hup) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                    _ = hup.recv() => {}
                }
                stop.cancel();
                return;
            }
        }
        let _ = tokio::signal::ctrl_c().await;
        stop.cancel();
    });
}

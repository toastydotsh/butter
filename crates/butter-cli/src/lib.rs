//! The butter command line, installed as `butter` and as its short name,
//! `btr`.

mod agent;
mod commands;
mod http;
mod progress;
mod ssh;
mod ui;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Version control for people and AI agents working together.
#[derive(Parser)]
#[command(name = "butter", version)]
struct Cli {
    #[command(flatten)]
    global: ui::Global,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(visible_alias = "a")]
    Abandon(commands::rewrite::AbandonArgs),
    #[command(visible_alias = "abs")]
    Absorb(commands::rewrite::AbsorbArgs),
    Agents(commands::agents::Args),
    Bookmark(commands::bookmark::Args),
    Clone(commands::sync::CloneArgs),
    #[command(visible_aliases = ["d", "desc"])]
    Describe(commands::describe::Args),
    Diff(commands::diff::Args),
    #[command(visible_alias = "e")]
    Edit(commands::rewrite::EditArgs),
    Export(commands::git::ExportArgs),
    Fetch(commands::sync::FetchArgs),
    Gc(commands::gc::Args),
    Git(commands::git::GitArgs),
    Hook(commands::hook::Args),
    Import(commands::git::ImportArgs),
    Init(commands::init::Args),
    Large(commands::large::Args),
    Log(commands::log::Args),
    Mark(commands::note::MarkArgs),
    #[command(visible_alias = "n")]
    New(commands::new::Args),
    Note(commands::note::NoteArgs),
    Op(commands::op::Args),
    #[command(visible_alias = "p")]
    Peek(commands::peek::Args),
    Push(commands::sync::PushArgs),
    Rebase(commands::rewrite::RebaseArgs),
    Redact(commands::redact::RedactArgs),
    #[command(visible_alias = "U")]
    Redo(commands::redo::Args),
    #[command(visible_aliases = ["tag", "rel"])]
    Release(commands::release::Args),
    Remote(commands::sync::RemoteArgs),
    RemoveFile(commands::redact::RemoveFileArgs),
    Review(commands::review::Args),
    Setup(commands::setup::Args),
    Shell(commands::shell::Args),
    #[command(visible_alias = "sq")]
    Squash(commands::rewrite::SquashArgs),
    #[command(visible_alias = "s")]
    Status(commands::status::Args),
    #[command(visible_alias = "tl")]
    Timeline(commands::timeline::Args),
    Trust(commands::trust::Args),
    #[command(visible_alias = "u")]
    Undo(commands::undo::Args),
    Unredact(commands::redact::UnredactArgs),
    Verify(commands::verify::Args),
    Watch(commands::watch::Args),
    #[command(visible_alias = "w")]
    Workspace(commands::workspace::Args),
}

/// The command line's definition, for completions.
pub(crate) fn command() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}

/// Runs the command line, as `butter` or its short name, `btr`.
pub fn run() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Abandon(args) => commands::rewrite::abandon(&cli.global, args),
        Command::Absorb(args) => commands::rewrite::absorb(&cli.global, args),
        Command::Agents(args) => commands::agents::run(&cli.global, args),
        Command::Bookmark(args) => commands::bookmark::run(&cli.global, args),
        Command::Clone(args) => commands::sync::clone(&cli.global, args),
        Command::Describe(args) => commands::describe::run(&cli.global, args),
        Command::Diff(args) => commands::diff::run(&cli.global, args),
        Command::Edit(args) => commands::rewrite::edit(&cli.global, args),
        Command::Export(args) => commands::git::export(&cli.global, args),
        Command::Fetch(args) => commands::sync::fetch(&cli.global, args),
        Command::Gc(args) => commands::gc::run(&cli.global, args),
        Command::Git(args) => commands::git::git(&cli.global, args),
        Command::Hook(args) => commands::hook::run(&cli.global, args),
        Command::Import(args) => commands::git::import(&cli.global, args),
        Command::Init(args) => commands::init::run(&cli.global, args),
        Command::Large(args) => commands::large::run(&cli.global, args),
        Command::Log(args) => commands::log::run(&cli.global, args),
        Command::Mark(args) => commands::note::mark(&cli.global, args),
        Command::New(args) => commands::new::run(&cli.global, args),
        Command::Note(args) => commands::note::note(&cli.global, args),
        Command::Op(args) => commands::op::run(&cli.global, args),
        Command::Peek(args) => commands::peek::run(&cli.global, args),
        Command::Push(args) => commands::sync::push(&cli.global, args),
        Command::Rebase(args) => commands::rewrite::rebase(&cli.global, args),
        Command::Redact(args) => commands::redact::redact(&cli.global, args),
        Command::Redo(args) => commands::redo::run(&cli.global, args),
        Command::Release(args) => commands::release::run(&cli.global, args),
        Command::Remote(args) => commands::sync::remote(&cli.global, args),
        Command::RemoveFile(args) => commands::redact::remove_file(&cli.global, args),
        Command::Review(args) => commands::review::run(&cli.global, args),
        Command::Setup(args) => commands::setup::run(args),
        Command::Shell(args) => commands::shell::run(args),
        Command::Squash(args) => commands::rewrite::squash(&cli.global, args),
        Command::Status(args) => commands::status::run(&cli.global, args),
        Command::Timeline(args) => commands::timeline::run(&cli.global, args),
        Command::Trust(args) => commands::trust::run(&cli.global, args),
        Command::Undo(args) => commands::undo::run(&cli.global, args),
        Command::Unredact(args) => commands::redact::unredact(&cli.global, args),
        Command::Verify(args) => commands::verify::run(&cli.global, args),
        Command::Watch(args) => commands::watch::run(&cli.global, args),
        Command::Workspace(args) => commands::workspace::run(&cli.global, args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

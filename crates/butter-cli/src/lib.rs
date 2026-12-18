//! The butter command line, installed as `butter` and as its short name,
//! `btr`.

mod agent;
mod commands;
mod http;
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
    Abandon(commands::rewrite::AbandonArgs),
    Absorb(commands::rewrite::AbsorbArgs),
    Agents(commands::agents::Args),
    Bookmark(commands::bookmark::Args),
    Clone(commands::sync::CloneArgs),
    Describe(commands::describe::Args),
    Diff(commands::diff::Args),
    Edit(commands::rewrite::EditArgs),
    Fetch(commands::sync::FetchArgs),
    Gc(commands::gc::Args),
    Hook(commands::hook::Args),
    Init(commands::init::Args),
    Large(commands::large::Args),
    Log(commands::log::Args),
    Mark(commands::note::MarkArgs),
    New(commands::new::Args),
    Note(commands::note::NoteArgs),
    Op(commands::op::Args),
    Peek(commands::peek::Args),
    Push(commands::sync::PushArgs),
    Rebase(commands::rewrite::RebaseArgs),
    Redact(commands::redact::RedactArgs),
    Redo(commands::redo::Args),
    Release(commands::release::Args),
    Remote(commands::sync::RemoteArgs),
    RemoveFile(commands::redact::RemoveFileArgs),
    Review(commands::review::Args),
    Setup(commands::setup::Args),
    Shell(commands::shell::Args),
    Squash(commands::rewrite::SquashArgs),
    Status(commands::status::Args),
    Timeline(commands::timeline::Args),
    Trust(commands::trust::Args),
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
        Command::Fetch(args) => commands::sync::fetch(&cli.global, args),
        Command::Gc(args) => commands::gc::run(&cli.global, args),
        Command::Hook(args) => commands::hook::run(&cli.global, args),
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
